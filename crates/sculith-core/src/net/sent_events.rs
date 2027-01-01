//! The order of packets while plugins look at them.
//!
//! Game code sends packets while it holds locks that a callback may need. Such
//! a send only appends its packet here, and one task per connection runs the
//! callbacks of `PacketSentEvent`. Everything sent in the meantime waits behind
//! it, so the client receives all packets in the order in which they were sent.

use std::{
    collections::VecDeque,
    future::Future,
    mem,
    sync::{
        Arc, Mutex, MutexGuard, PoisonError,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    time::{Duration, Instant},
};

use bytes::Bytes;
use tokio::sync::Notify;
use tracing::warn;

use crate::{
    entity::player::Player,
    plugin::{PluginManager, server::packet::PacketSentEvent},
    server::Server,
};

use super::decrement_pending_bytes;

/// The packet unless a callback cancelled it, and the packets that callbacks added.
pub type FilteredPacket = (Option<Bytes>, Vec<Bytes>);

/// How often in a row the callback of one packet may send the next one before
/// these packets go out without callbacks. Handlers that answer each other
/// would otherwise never stop.
const MAX_DEPTH: u8 = 3;

/// How long a send that needs the result of its callbacks waits for the packets before it.
const TURN_LIMIT: Duration = Duration::from_secs(5);

/// How many packets one task handles before it lets others run, and for how long.
const PACKETS_PER_TURN: u8 = 32;
const TURN_TIME: Duration = Duration::from_millis(1);

/// How many packets on all connections may wait for plugins before players
/// take turns with their steps. Light handlers need most of a tick for them.
const MANY_WAITING: usize = 8 * 1024;

/// How many may wait before ticks are held back.
const TOO_MANY_WAITING: usize = 4 * MANY_WAITING;

/// How long ticks are held back at most. A plugin that hangs must not stop the server.
const MAX_PAUSE: Duration = Duration::from_secs(1);

/// In how many seconds of a minute plugins may be behind before the log names them.
const MAX_LATE_SECONDS: u8 = 5;

tokio::task_local! {
    static CALLBACK: Callback;
}

/// The callbacks that run now, for the packets they send themselves.
#[derive(Clone, Copy)]
pub struct Callback {
    connection: usize,
    depth: u8,
}

fn current_callback() -> Option<Callback> {
    CALLBACK.try_with(|callback| *callback).ok()
}

/// Keeps a plugin call that runs in another task part of the packet callback
/// that started it. Packets it sends then go out before the packet of the event.
#[derive(Clone, Copy)]
pub struct PacketCallback(Option<Callback>);

impl PacketCallback {
    #[must_use]
    pub fn current() -> Self {
        Self(current_callback())
    }

    pub async fn scope<F: Future>(self, call: F) -> F::Output {
        match self.0 {
            Some(callback) => CALLBACK.scope(callback, call).await,
            None => call.await,
        }
    }
}

/// The side of a connection that the task in [`deliver`] needs.
pub trait Connection: Sync {
    type Packet: Send;

    fn sent_events(&self) -> &SentEvents<Self::Packet>;

    fn run_callbacks(&self, data: Bytes) -> impl Future<Output = FilteredPacket> + Send;

    /// The packet to send when its callbacks may not run. Clients of other
    /// versions need the callbacks, because these translate the packet.
    fn without_callbacks(&self, data: Bytes) -> Option<Bytes>;

    /// Hands a packet to the network writer, whatever waits here.
    fn publish(&self, packet: Self::Packet, reserved: usize);

    fn publish_filtered(&self, packet: FilteredPacket);

    fn closed(&self) -> impl Future<Output = ()> + Send;
}

enum Entry<P> {
    Event {
        data: Bytes,
        reserved: usize,
        depth: u8,
    },
    Ready {
        packet: P,
        reserved: usize,
    },
}

struct Queue<P> {
    waiting: VecDeque<Entry<P>>,
    /// Sent by the callbacks that run now. These packets go out before the
    /// packet that the callbacks are about.
    nested: VecDeque<Entry<P>>,
    /// How many packets have ever joined `waiting`, and how many of them are out.
    accepted: u64,
    done: u64,
    /// The lowest value of `done` that somebody waits for.
    awaited: Option<u64>,
}

impl<P> Queue<P> {
    fn accept(&mut self, entry: Entry<P>) {
        self.accepted += 1;
        self.waiting.push_back(entry);
    }

    /// Counts everything that has left `waiting`. `true` if somebody waited for it.
    fn advance(&mut self) -> bool {
        self.done = self.accepted - self.waiting.len() as u64;
        let reached = self.awaited.is_some_and(|position| position <= self.done);
        if reached {
            self.awaited = None;
        }
        reached
    }
}

// Every packet to every viewer reads `busy`. It comes first, next to the fields
// of the connection that each send reads anyway.
#[repr(C)]
pub struct SentEvents<P> {
    /// Set with the first packet and cleared once the last one has reached the
    /// network writer. A send that reads `false` may go there directly.
    busy: AtomicBool,
    inner: Box<Inner<P>>,
}

struct Inner<P> {
    queue: Mutex<Queue<P>>,
    progress: Notify,
    pending_bytes: Arc<AtomicUsize>,
    // A native library has its own copy of every task-local and of Tokio. The
    // task and its callbacks must use those of the executable, whoever sends.
    start: fn(&Arc<Player>) -> bool,
    current_callback: fn() -> Option<Callback>,
}

impl<P> SentEvents<P> {
    /// `start` runs [`deliver`] for the player's connection. `false` if it is closed.
    pub(crate) fn new(pending_bytes: Arc<AtomicUsize>, start: fn(&Arc<Player>) -> bool) -> Self {
        let inner = Inner {
            queue: Mutex::new(Queue {
                waiting: VecDeque::new(),
                nested: VecDeque::new(),
                accepted: 0,
                done: 0,
                awaited: None,
            }),
            progress: Notify::new(),
            pending_bytes,
            start,
            current_callback,
        };
        Self {
            busy: AtomicBool::new(false),
            inner: Box::new(inner),
        }
    }

    fn lock(&self) -> MutexGuard<'_, Queue<P>> {
        self.inner
            .queue
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }

    fn callback(&self) -> Option<Callback> {
        (self.inner.current_callback)()
    }

    fn id(&self) -> usize {
        std::ptr::from_ref(self).addr()
    }

    pub(crate) fn is_busy(&self) -> bool {
        self.busy.load(Ordering::Acquire)
    }

    /// Passes a packet without callbacks to `publish`, or appends it if others are ahead of it.
    pub(crate) fn follow(
        &self,
        packet: P,
        reserved: usize,
        publish: impl FnOnce(P) -> bool,
    ) -> bool {
        // Almost every packet to every viewer goes this way, so it must not be copied around.
        if !self.is_busy() {
            return publish(packet);
        }
        self.join(packet, reserved).is_none_or(publish)
    }

    /// Appends the packet. It is returned if nothing is ahead of it any more.
    #[cold]
    fn join(&self, packet: P, reserved: usize) -> Option<P> {
        let nested = self
            .callback()
            .is_some_and(|callback| callback.connection == self.id());
        let mut queue = self.lock();
        // The task clears the flag under this lock.
        if !self.is_busy() || (nested && queue.nested.is_empty()) {
            return Some(packet);
        }
        let entry = Entry::Ready { packet, reserved };
        if nested {
            queue.nested.push_back(entry);
        } else {
            queue.accept(entry);
        }
        None
    }

    /// Appends a packet whose callbacks have yet to run. `reserved` bytes count
    /// as pending until then. `false` if the connection is closed.
    pub(crate) fn defer(
        &self,
        server: &Server,
        player: &Arc<Player>,
        data: Bytes,
        reserved: usize,
    ) -> bool {
        let callback = self.callback();
        let entry = Entry::Event {
            data,
            reserved,
            depth: callback.map_or(0, |callback| callback.depth.saturating_add(1)),
        };
        let waiting = &server.plugin_manager.waiting_packets;
        waiting.fetch_add(1, Ordering::Relaxed);
        let mut queue = self.lock();
        if self.is_busy() {
            if callback.is_some_and(|callback| callback.connection == self.id()) {
                queue.nested.push_back(entry);
            } else {
                queue.accept(entry);
            }
            return true;
        }
        queue.accept(entry);
        self.busy.store(true, Ordering::Release);
        drop(queue);
        let started = (self.inner.start)(player);
        if !started {
            self.discard(waiting, Vec::new());
        }
        started
    }

    /// Counts the entry before as done and returns the next one.
    fn take(&self) -> Option<Entry<P>> {
        let mut queue = self.lock();
        let reached = queue.advance();
        let entry = queue.waiting.pop_front();
        if entry.is_none() {
            if queue.waiting.capacity() > usize::from(PACKETS_PER_TURN) * 8 {
                queue.waiting = VecDeque::new();
            }
            self.busy.store(false, Ordering::Release);
        }
        drop(queue);
        if reached {
            self.inner.progress.notify_waiters();
        }
        entry
    }

    /// Drops everything that waits, because the connection is closed.
    fn discard(&self, waiting: &AtomicUsize, held: Vec<Held<P>>) {
        let mut queue = self.lock();
        let mut entries = mem::take(&mut queue.nested);
        entries.append(&mut queue.waiting);
        for mut packet in held {
            entries.append(&mut packet.nested);
        }
        let mut events = 0;
        let mut bytes = 0;
        for entry in entries {
            match entry {
                Entry::Event { reserved, .. } => {
                    events += 1;
                    bytes += reserved;
                }
                Entry::Ready { reserved, .. } => bytes += reserved,
            }
        }
        // The counters must be right once those who wait for these packets go on.
        waiting.fetch_sub(events, Ordering::Relaxed);
        decrement_pending_bytes(&self.inner.pending_bytes, bytes);
        queue.advance();
        self.busy.store(false, Ordering::Release);
        drop(queue);
        self.inner.progress.notify_waiters();
    }

    /// Whether the packets ahead may wait for the plugin that is the caller
    /// here. To wait for them would then never end.
    pub(crate) fn is_behind_caller(&self, server: &Server) -> bool {
        self.is_busy()
            && (self.callback().is_some()
                || server
                    .plugin_manager
                    .is_caller_listening::<PacketSentEvent>())
    }

    /// Blocks until the packets sent so far have gone through their callbacks.
    /// Plugins then see all packets in the order in which the client gets them.
    pub(crate) fn wait_for_turn(&self, server: &Arc<Server>) {
        if self.is_busy() && !self.is_behind_caller(server) {
            PluginManager::wait_for_handlers(server, self.turn(server));
        }
    }

    /// The same for asynchronous code.
    pub(crate) async fn turn(&self, server: &Server) {
        if !self.is_busy() || self.is_behind_caller(server) {
            return;
        }
        if tokio::time::timeout(TURN_LIMIT, self.passed())
            .await
            .is_err()
        {
            warn!(
                "Plugins needed more than {} seconds for the packets of one player. \
                 They see the next packet before the ones that still wait",
                TURN_LIMIT.as_secs()
            );
        }
    }

    /// Waits until the packets that have been sent by now are out.
    pub(crate) async fn passed(&self) {
        let position = {
            let queue = self.lock();
            if !self.is_busy() {
                return;
            }
            queue.accepted
        };
        loop {
            let progress = self.inner.progress.notified();
            tokio::pin!(progress);
            progress.as_mut().enable();
            if !self.awaits(position) {
                return;
            }
            progress.await;
        }
    }

    /// Asks for a notification once `position` packets are out. `false` if they already are.
    fn awaits(&self, position: u64) -> bool {
        let mut queue = self.lock();
        let waits = queue.done < position;
        if waits {
            let awaited = queue.awaited.get_or_insert(position);
            *awaited = position.min(*awaited);
        }
        waits
    }
}

/// A packet that waits for the packets that its callbacks sent.
struct Held<P> {
    nested: VecDeque<Entry<P>>,
    packet: FilteredPacket,
}

struct Delivery<'a, P> {
    events: &'a SentEvents<P>,
    plugins: &'a PluginManager,
    held: Vec<Held<P>>,
    /// Bytes reserved for the packet that the plugins look at now.
    current: Option<usize>,
    finished: bool,
}

/// Runs the callbacks of the packets that wait on a connection until none is left.
pub async fn deliver<C: Connection>(client: &C, server: &Server) {
    let mut delivery = Delivery {
        events: client.sent_events(),
        plugins: &server.plugin_manager,
        held: Vec::new(),
        current: None,
        finished: false,
    };
    tokio::select! {
        biased;
        () = client.closed() => {},
        () = delivery.run(client) => {},
    }
}

impl<P: Send> Delivery<'_, P> {
    async fn run<C: Connection<Packet = P>>(&mut self, client: &C) {
        while !self.finished {
            let turn = self.plugins.packet_turn().await;
            self.take_turn(client).await;
            drop(turn);
            if !self.finished {
                tokio::task::yield_now().await;
            }
        }
    }

    async fn take_turn<C: Connection<Packet = P>>(&mut self, client: &C) {
        let started = Instant::now();
        for _ in 0..PACKETS_PER_TURN {
            let Some(entry) = self.next(client) else {
                self.finished = true;
                return;
            };
            match entry {
                Entry::Ready { packet, reserved } => client.publish(packet, reserved),
                Entry::Event {
                    data,
                    reserved,
                    depth,
                } => {
                    self.current = Some(reserved);
                    let packet = if depth < MAX_DEPTH {
                        let callback = Callback {
                            connection: self.events.id(),
                            depth,
                        };
                        CALLBACK.scope(callback, client.run_callbacks(data)).await
                    } else {
                        warn_about_loop();
                        (client.without_callbacks(data), Vec::new())
                    };
                    self.release_current();
                    let nested = mem::take(&mut self.events.lock().nested);
                    if nested.is_empty() {
                        client.publish_filtered(packet);
                    } else {
                        self.held.push(Held { nested, packet });
                    }
                }
            }
            if started.elapsed() >= TURN_TIME {
                return;
            }
        }
    }

    fn next<C: Connection<Packet = P>>(&mut self, client: &C) -> Option<Entry<P>> {
        while let Some(held) = self.held.last_mut() {
            if let Some(entry) = held.nested.pop_front() {
                return Some(entry);
            }
            if let Some(held) = self.held.pop() {
                client.publish_filtered(held.packet);
            }
        }
        self.events.take()
    }
}

impl<P> Delivery<'_, P> {
    fn release_current(&mut self) {
        if let Some(reserved) = self.current.take() {
            self.plugins.waiting_packets.fetch_sub(1, Ordering::Relaxed);
            decrement_pending_bytes(&self.events.inner.pending_bytes, reserved);
        }
    }
}

impl<P> Drop for Delivery<'_, P> {
    fn drop(&mut self) {
        self.release_current();
        if !self.finished {
            self.events
                .discard(&self.plugins.waiting_packets, mem::take(&mut self.held));
        }
    }
}

#[cold]
fn warn_about_loop() {
    static WARNED: AtomicBool = AtomicBool::new(false);
    if !WARNED.swap(true, Ordering::Relaxed) {
        warn!(
            "Plugins keep answering sent packets with new packets. \
             Every packet after the {MAX_DEPTH}rd in a row is sent without PacketSentEvent"
        );
    }
}

/// Decides for one world when viewers see the steps of players.
///
/// A step goes to everybody around, so in a crowd these are almost all packets.
/// While plugins are behind, the players take turns. Viewers then only get the
/// latest position of a player, and every tick as many as plugins can handle.
#[derive(Default)]
pub struct StepPacing {
    withholds: AtomicBool,
    /// Whose turn it is, as an index into the players of the world.
    next: AtomicUsize,
}

impl StepPacing {
    /// Called in every tick before players move.
    pub(crate) fn begin(&self, plugins: &PluginManager) {
        if plugins.waiting_packets.load(Ordering::Relaxed) >= MANY_WAITING {
            self.withholds.store(true, Ordering::Relaxed);
        }
    }

    /// Whether steps have to wait for [`Self::take_turns`].
    pub(crate) fn withholds(&self) -> bool {
        self.withholds.load(Ordering::Relaxed)
    }

    /// Called after the players have moved. `show` sends the steps of a player
    /// that viewers have missed, and returns whether there were any.
    pub(crate) fn take_turns(
        &self,
        plugins: &PluginManager,
        players: usize,
        mut show: impl FnMut(usize) -> bool,
    ) {
        if !self.withholds() {
            return;
        }
        plugins.packets_are_late.store(true, Ordering::Relaxed);
        // Everybody gets a turn about once per second, however far behind plugins are.
        let mut due = players.div_ceil(20);
        let first = self.next.load(Ordering::Relaxed);
        for index in (first..).take(players).map(|index| index % players) {
            if due == 0 && plugins.waiting_packets.load(Ordering::Relaxed) >= MANY_WAITING {
                self.next.store(index, Ordering::Relaxed);
                return;
            }
            if show(index) {
                due = due.saturating_sub(1);
            }
        }
        self.withholds.store(false, Ordering::Relaxed);
    }
}

/// Holds ticks back when turns are not enough. Otherwise the clients would
/// receive everything later and later.
#[derive(Default)]
pub struct TickPause {
    since: Option<Instant>,
    /// Start of the minute that the next two fields belong to.
    minute: Option<Instant>,
    last_late_second: Option<u64>,
    late_seconds: u8,
}

impl TickPause {
    /// When to ask again, or `None` if ticks may start.
    pub(crate) fn poll(&mut self, plugins: &PluginManager, now: Instant) -> Option<Instant> {
        let too_many = plugins.waiting_packets.load(Ordering::Relaxed) >= TOO_MANY_WAITING;
        if (plugins.packets_are_late.swap(false, Ordering::Relaxed) || too_many)
            && self.is_late_again(now)
        {
            warn!(
                "Plugins need too long for all the packets the server sends: {}. Players see \
                 each other move less often because of that. A handler that names its packet \
                 types only receives those",
                plugins.packet_listeners::<PacketSentEvent>().join(", ")
            );
        }
        if !too_many {
            self.since = None;
            return None;
        }
        let since = *self.since.get_or_insert(now);
        if now.duration_since(since) < MAX_PAUSE {
            return Some(now + Duration::from_millis(1));
        }
        self.since = Some(now);
        None
    }

    /// `true` once per minute, as soon as this was called in enough different seconds.
    fn is_late_again(&mut self, now: Instant) -> bool {
        let start = *self.minute.get_or_insert(now);
        let mut second = now.duration_since(start).as_secs();
        if second >= 60 {
            self.minute = Some(now);
            self.last_late_second = None;
            self.late_seconds = 0;
            second = 0;
        }
        if self.last_late_second.replace(second) == Some(second) {
            return false;
        }
        self.late_seconds += 1;
        self.late_seconds == MAX_LATE_SECONDS
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ticks_wait_for_plugins_but_not_for_one_that_hangs() {
        let plugins = PluginManager::new(Vec::new());
        let mut pause = TickPause::default();
        let start = Instant::now();
        let mut may_tick = |waiting, millis| {
            plugins.waiting_packets.store(waiting, Ordering::Relaxed);
            let now = start + Duration::from_millis(millis);
            let retry = pause.poll(&plugins, now);
            assert!(retry.is_none_or(|retry| retry > now));
            retry.is_none()
        };
        assert!(may_tick(0, 0));
        assert!(!may_tick(TOO_MANY_WAITING, 1));
        assert!(may_tick(TOO_MANY_WAITING - 1, 50));

        assert!(!may_tick(TOO_MANY_WAITING * 2, 100));
        assert!(!may_tick(TOO_MANY_WAITING * 2, 1_099));
        assert!(may_tick(TOO_MANY_WAITING * 2, 1_100));
        assert!(!may_tick(TOO_MANY_WAITING * 3, 1_101));
    }

    #[test]
    fn the_log_names_slow_plugins_once_per_minute() {
        let mut pause = TickPause::default();
        let start = Instant::now();
        let warnings: Vec<_> = (0..120_000)
            .step_by(50)
            // Late for the last 300 ms of every other second.
            .filter(|millis| millis % 2_000 >= 1_700)
            .filter(|&millis| pause.is_late_again(start + Duration::from_millis(millis)))
            .collect();
        assert_eq!(warnings.len(), 2);
        assert!(warnings[0] < 12_000 && warnings[1] >= 60_000);
    }

    /// Everybody walks all the time, and everybody sees everybody.
    #[test]
    fn players_take_turns_with_as_many_steps_as_plugins_can_handle() {
        const PLAYERS: usize = 200;
        let plugins = PluginManager::new(Vec::new());
        let waiting = &plugins.waiting_packets;
        let pacing = StepPacing::default();
        let mut last_shown = [0; PLAYERS];
        for tick in 1..=400 {
            let handled = 2_500.min(waiting.load(Ordering::Relaxed));
            waiting.fetch_sub(handled, Ordering::Relaxed);
            pacing.begin(&plugins);
            let mut show = |player: usize| {
                last_shown[player] = tick;
                waiting.fetch_add(PLAYERS - 1, Ordering::Relaxed);
                true
            };
            if !pacing.withholds() {
                assert_eq!(tick, 1);
                (0..PLAYERS).for_each(|player| assert!(show(player)));
            }
            pacing.take_turns(&plugins, PLAYERS, &mut show);
            if tick > 20 {
                assert!(last_shown.iter().all(|shown| tick - shown <= 20));
            }
            if tick > 200 {
                // No more than that wait, and plugins are still busy all the time.
                let waiting = waiting.load(Ordering::Relaxed);
                assert!((MANY_WAITING..MANY_WAITING + PLAYERS).contains(&waiting));
            }
        }

        // Nobody is left out once plugins have caught up.
        waiting.store(0, Ordering::Relaxed);
        pacing.begin(&plugins);
        let mut shown = Vec::new();
        pacing.take_turns(&plugins, 3, |player| {
            shown.push(player);
            true
        });
        shown.sort_unstable();
        assert_eq!(shown, [0, 1, 2]);
        assert!(!pacing.withholds());
    }
}
