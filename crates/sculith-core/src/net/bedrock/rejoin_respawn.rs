use std::collections::hash_map::Entry;
use std::sync::{Arc, LazyLock, Mutex, MutexGuard, PoisonError, Weak};
use std::time::Duration;

use rustc_hash::FxHashMap;
use sculith_util::host_static::HostStatic;

use crate::entity::player::Player;

use super::BedrockClient;

// Native plugins can have their own drop glue for the client and its activity.
// Keep the handshake state outside their layouts.
pub static PENDING: HostStatic<LazyLock<Mutex<FxHashMap<usize, PendingRejoin>>>> =
    HostStatic::new(LazyLock::new(Mutex::default));

#[derive(Clone, Copy)]
pub enum RejoinPhase {
    Initialized = 1,
    SearchingQueued = 2,
    Joined = 4,
}

const ALL_PHASES: u8 =
    RejoinPhase::Initialized as u8 | RejoinPhase::SearchingQueued as u8 | RejoinPhase::Joined as u8;
const CLAIMED: u8 = 8;
const MANUAL_FALLBACK_DELAY: Duration = Duration::from_secs(2);

#[derive(Default)]
struct DeferredManualRespawn {
    ready: bool,
    action: bool,
}

impl DeferredManualRespawn {
    const fn is_empty(&self) -> bool {
        !self.ready && !self.action
    }
}

pub struct PendingRejoin {
    player: Weak<Player>,
    attempt: Arc<()>,
    phases: u8,
    manual: DeferredManualRespawn,
}

impl PendingRejoin {
    fn attempt(&self, client_key: usize) -> Attempt {
        Attempt {
            client_key,
            token: self.attempt.clone(),
        }
    }

    fn matches_player(&self, player: &Player) -> bool {
        std::ptr::eq(self.player.as_ptr(), player)
    }

    const fn claimed(&self) -> bool {
        self.phases & CLAIMED != 0
    }

    const fn observe(&mut self, phase: RejoinPhase) -> bool {
        self.phases |= phase as u8;
        if self.phases == ALL_PHASES {
            self.phases |= CLAIMED;
            return true;
        }
        false
    }

    fn resume_manual(&self) {
        if self.manual.is_empty() {
            return;
        }
        let Some(player) = self.player.upgrade() else {
            return;
        };
        let Some(client) = player.client.bedrock() else {
            return;
        };
        if is_attached(client, &player) {
            client.resume_bedrock_manual_respawn(&player, self.manual.ready, self.manual.action);
        }
    }
}

fn is_attached(client: &BedrockClient, player: &Player) -> bool {
    !client.is_closed()
        && client
            .player
            .load()
            .as_deref()
            .is_some_and(|attached| std::ptr::eq(attached, player))
}

fn key(client: &BedrockClient) -> usize {
    std::ptr::from_ref(client).addr()
}

fn pending() -> MutexGuard<'static, FxHashMap<usize, PendingRejoin>> {
    PENDING.lock().unwrap_or_else(PoisonError::into_inner)
}

fn remove_if(
    client_key: usize,
    matches: impl FnOnce(&PendingRejoin) -> bool,
) -> Option<PendingRejoin> {
    let mut entries = pending();
    let Entry::Occupied(entry) = entries.entry(client_key) else {
        return None;
    };
    matches(entry.get()).then(|| entry.remove())
}

pub fn arm(player: &Arc<Player>) {
    let Some(client) = player
        .client
        .bedrock()
        .filter(|client| client.is_current_protocol() && player.living_entity.is_dead_or_dying())
    else {
        return;
    };
    let mut entries = pending();
    let client_key = key(client);
    if client.is_closed()
        || entries
            .get(&client_key)
            .is_some_and(|entry| entry.matches_player(player))
    {
        return;
    }
    entries.insert(
        client_key,
        PendingRejoin {
            player: Arc::downgrade(player),
            attempt: Arc::new(()),
            phases: 0,
            manual: DeferredManualRespawn::default(),
        },
    );
}

pub fn forget(client: &BedrockClient) {
    pending().remove(&key(client));
}

fn claim(
    client: &BedrockClient,
    player: &Player,
    phase: RejoinPhase,
) -> Option<(Arc<Player>, RejoinRespawn)> {
    let mut entries = pending();
    let client_key = key(client);
    let entry = entries.get_mut(&client_key)?;
    if !entry.matches_player(player) || !is_attached(client, player) || !entry.observe(phase) {
        return None;
    }
    Some((
        entry.player.upgrade()?,
        RejoinRespawn(Some(entry.attempt(client_key))),
    ))
}

pub fn note(client: &BedrockClient, player: &Player, phase: RejoinPhase) {
    if let Some((player, attempt)) = claim(client, player, phase) {
        player.request_bedrock_rejoin_respawn(attempt);
    }
}

fn defer(
    client: &BedrockClient,
    player: &Player,
    record: impl FnOnce(&mut DeferredManualRespawn),
) -> bool {
    let client_key = key(client);
    let fallback = {
        let mut entries = pending();
        let Some(entry) = entries
            .get_mut(&client_key)
            .filter(|entry| entry.matches_player(player) && is_attached(client, player))
        else {
            return false;
        };
        let fallback =
            (!entry.claimed() && entry.manual.is_empty()).then(|| entry.attempt(client_key));
        record(&mut entry.manual);
        fallback
    };
    if let Some(attempt) = fallback
        && let Some(connection) = player.client.bedrock().cloned()
    {
        let deadline = tokio::time::Instant::now() + MANUAL_FALLBACK_DELAY;
        // A client may wait for the server's Ready before it acknowledges the initial spawn.
        drop(client.spawn_task(async move {
            tokio::select! {
                biased;
                () = connection.await_close_interrupt() => {}
                () = tokio::time::sleep_until(deadline) => attempt.expire(),
            }
        }));
    }
    true
}

pub fn defer_ready(client: &BedrockClient, player: &Arc<Player>) -> bool {
    defer(client, player, |manual| manual.ready = true)
}

pub fn defer_action(client: &BedrockClient, player: &Arc<Player>) -> bool {
    defer(client, player, |manual| manual.action = true)
}

pub fn abort(client: &BedrockClient, player: &Player) {
    // A claimed entry belongs to the task until its world-change reservation is released.
    if let Some(entry) = remove_if(key(client), |entry| {
        entry.matches_player(player) && !entry.claimed()
    }) {
        entry.resume_manual();
    }
}

struct Attempt {
    client_key: usize,
    token: Arc<()>,
}

impl Attempt {
    fn remove_if(&self, matches: impl FnOnce(&PendingRejoin) -> bool) -> Option<PendingRejoin> {
        remove_if(self.client_key, |entry| {
            Arc::ptr_eq(&entry.attempt, &self.token) && matches(entry)
        })
    }

    fn expire(&self) {
        if let Some(entry) = self.remove_if(|entry| !entry.claimed()) {
            entry.resume_manual();
        }
    }
}

pub struct RejoinRespawn(Option<Attempt>);

impl RejoinRespawn {
    fn remove(&mut self) -> Option<PendingRejoin> {
        self.0.take()?.remove_if(|_| true)
    }

    pub fn finish(mut self, complete: bool) {
        if let Some(entry) = self.remove()
            && !complete
        {
            entry.resume_manual();
        }
    }
}

impl Drop for RejoinRespawn {
    fn drop(&mut self) {
        drop(self.remove());
    }
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Weak};
    use std::time::Duration;

    use sculith_protocol::bedrock::server::{RespawnState, SRespawn};
    use sculith_protocol::{Packet, serial::PacketRead};

    use crate::net::bedrock::{play_input_session, split_raw_packet};

    use super::{
        MANUAL_FALLBACK_DELAY, PendingRejoin, RejoinPhase, abort, arm, claim, defer_action,
        defer_ready, key, pending,
    };

    #[test]
    fn claims_once_after_all_three_phases_in_any_order() {
        let initialized = RejoinPhase::Initialized;
        let searching = RejoinPhase::SearchingQueued;
        let joined = RejoinPhase::Joined;
        for order in [
            [initialized, searching, joined],
            [initialized, joined, searching],
            [searching, initialized, joined],
            [searching, joined, initialized],
            [joined, initialized, searching],
            [joined, searching, initialized],
        ] {
            let mut entry = PendingRejoin {
                player: Weak::new(),
                attempt: Arc::new(()),
                phases: 0,
                manual: super::DeferredManualRespawn::default(),
            };
            assert!(!entry.observe(order[0]));
            assert!(!entry.observe(order[0]));
            assert!(!entry.observe(order[1]));
            assert!(entry.observe(order[2]));
            assert!(entry.claimed());
            assert!(!entry.observe(order[2]));
        }
    }

    #[tokio::test]
    async fn cancellation_and_stale_guards_handle_only_their_attempt()
    -> Result<(), Box<dyn std::error::Error>> {
        let directory = tempfile::tempdir()?;
        let (_server, world, player, client) = play_input_session(&directory).await;
        client.set_player(player.clone());
        player.living_entity.health.store(0.0);
        let claim_all = || {
            assert!(claim(&client, &player, RejoinPhase::Initialized).is_none());
            assert!(claim(&client, &player, RejoinPhase::SearchingQueued).is_none());
            claim(&client, &player, RejoinPhase::Joined).map(|(_, attempt)| attempt)
        };

        assert!(!defer_ready(&client, &player));
        arm(&player);
        assert!(defer_ready(&client, &player));
        let client_key = key(&client);
        let old_timer = pending()
            .get(&client_key)
            .map(|entry| entry.attempt(client_key))
            .ok_or("attempt was not registered")?;
        let stale = claim_all().ok_or("first attempt was not claimed")?;
        abort(&client, &player);
        old_timer.expire();
        assert!(defer_action(&client, &player));

        client.clear_player();
        assert!(!defer_action(&client, &player));
        client.set_player(player.clone());
        arm(&player);
        old_timer.expire();
        let current = claim_all().ok_or("replacement attempt was not claimed")?;
        drop(stale);
        assert!(defer_ready(&client, &player));
        drop(current);
        assert!(!defer_action(&client, &player));

        world.players.store(Arc::default());
        client.clear_player();
        client.close().await;
        world.level.shutdown().await;
        Ok(())
    }

    #[tokio::test(start_paused = true)]
    async fn manual_ready_is_replayed_once_if_initialization_never_arrives()
    -> Result<(), Box<dyn std::error::Error>> {
        let directory = tempfile::tempdir()?;
        let (_server, world, player, client) = play_input_session(&directory).await;
        client.set_player(player.clone());
        player.living_entity.health.store(0.0);
        let mut outgoing = client
            .outgoing_packet_queue_recv
            .lock()
            .await
            .take()
            .ok_or("outgoing packet queue was already taken")?;

        arm(&player);
        assert!(defer_ready(&client, &player));
        let interval = Duration::from_millis(50);
        tokio::time::sleep(MANUAL_FALLBACK_DELAY.saturating_sub(interval)).await;
        assert!(outgoing.try_recv().is_err());
        assert!(defer_ready(&client, &player));

        let packet = tokio::time::timeout(interval * 2, outgoing.recv())
            .await?
            .ok_or("missing deferred respawn packet")?;
        let (id, payload) = split_raw_packet(&packet.data).ok_or("invalid packet frame")?;
        assert_eq!(i32::from(id), SRespawn::PACKET_ID);
        let respawn = SRespawn::read(&mut payload.as_ref())?;
        assert_eq!(respawn.state, RespawnState::ReadyToSpawn);
        assert_eq!(respawn.player_runtime_id.0, player.entity_id() as u64);
        assert!(!defer_ready(&client, &player));
        tokio::time::sleep(MANUAL_FALLBACK_DELAY).await;
        assert!(outgoing.try_recv().is_err());

        world.players.store(Arc::default());
        client.clear_player();
        client.close().await;
        world.level.shutdown().await;
        Ok(())
    }
}
