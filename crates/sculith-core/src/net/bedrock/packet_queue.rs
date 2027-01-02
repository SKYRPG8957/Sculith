//! One writer drains each connection. Producers only wake a parked writer.
//! The byte budget is reserved before enqueueing. The writer claims entries
//! under the queue lock and expands shared actor frames after releasing it.

use std::{
    collections::VecDeque,
    future::poll_fn,
    sync::{Arc, Mutex, MutexGuard},
    task::{Poll, Waker},
};

use super::shared_spawns::Spawns;
use bytes::Bytes;
use tokio::{sync::mpsc::error::SendError, task::coop};

#[derive(Clone, Copy)]
struct MotionBatch {
    room: usize,
    own_id: Option<u64>,
}

// A burst occupies one FIFO slot per connection. Keep its immutable payload
// shared until this writer actually needs the next bounded slice.
enum Entry<T, A> {
    Packet(T),
    CollisionPush(T),
    Spawns(Arc<Spawns<A>>),
    Actors { frames: Arc<[A]>, next: usize },
}

enum Read<'a, A> {
    Packets,
    Motion(MotionBatch),
    Writer(&'a mut Option<Arc<Spawns<A>>>),
}

const SPAWN_LOOKAHEAD: usize = 16;

#[derive(Clone, Copy)]
enum Waiting {
    Any,
    Motion(MotionBatch),
    Gameplay,
}

impl Waiting {
    const fn motion(self) -> Option<MotionBatch> {
        match self {
            Self::Motion(batch) => Some(batch),
            Self::Any | Self::Gameplay => None,
        }
    }
}

struct State<T, A> {
    frames: VecDeque<Entry<T, A>>,
    closed: bool,
    reader: Option<Waker>,
    waiting: Waiting,
}

struct Shared<T, A> {
    state: Mutex<State<T, A>>,
}

impl<T, A> Shared<T, A> {
    fn lock(&self) -> MutexGuard<'_, State<T, A>> {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn close(&self) -> Option<Waker> {
        let mut state = self.lock();
        state.closed = true;
        state.reader.take()
    }
}

impl<T: From<A>, A: Clone> Shared<T, A> {
    fn drain<'a>(
        &'a self,
        mut state: MutexGuard<'a, State<T, A>>,
        out: &mut Vec<T>,
        limit: usize,
        keep_groups: bool,
    ) -> usize {
        // Only this writer can pop entries. Count the visible prefix before
        // releasing the lock so a new arrival cannot extend a motion deadline.
        let mut visible = state.frames.len();
        let mut room = limit;
        let reader = state.reader.take();
        state.waiting = Waiting::Any;
        loop {
            let mut actors = None;
            while room != 0 && visible != 0 {
                if keep_groups && matches!(state.frames.front(), Some(Entry::Spawns(_))) {
                    break;
                }
                let Some(entry) = state.frames.pop_front() else {
                    break;
                };
                visible -= 1;
                let (frames, next) = match entry {
                    Entry::Packet(frame) | Entry::CollisionPush(frame) => {
                        out.push(frame);
                        room -= 1;
                        continue;
                    }
                    Entry::Actors { frames, next } => (frames, next),
                    // Only explicit per-frame reads can split a shared spawn group.
                    Entry::Spawns(batch) => (Arc::clone(&batch.frames), 0),
                };
                let count = room.min(frames.len() - next);
                let end = next + count;
                room -= count;
                if end < frames.len() {
                    state.frames.push_front(Entry::Actors {
                        frames: Arc::clone(&frames),
                        next: end,
                    });
                }
                actors = Some((frames, next..end));
                break;
            }
            if state.frames.is_empty() && state.frames.capacity() > 4 * super::MAX_BATCH_PACKETS {
                state.frames = VecDeque::new();
            }
            drop(state);
            let Some((frames, range)) = actors else {
                break;
            };
            out.extend(frames[range].iter().cloned().map(T::from));
            if visible == 0 || room == 0 {
                break;
            }
            state = self.lock();
        }
        drop(reader);
        limit - room
    }
}

// The client owns the only sender. Producers share the client by reference.
pub(super) struct PacketSender<T, A = Bytes>(Arc<Shared<T, A>>);
pub(super) struct PacketReceiver<T, A = Bytes>(Arc<Shared<T, A>>);

pub(super) fn channel<T, A>() -> (PacketSender<T, A>, PacketReceiver<T, A>) {
    let shared = Arc::new(Shared {
        state: Mutex::new(State {
            frames: VecDeque::new(),
            closed: false,
            reader: None,
            waiting: Waiting::Any,
        }),
    });
    (PacketSender(Arc::clone(&shared)), PacketReceiver(shared))
}

impl<T: From<A>, A: Clone> PacketSender<T, A> {
    #[cfg(test)]
    pub(super) fn send(&self, packet: T) -> Result<(), SendError<T>> {
        self.send_classified(packet, |_, _| false)
    }

    pub(super) fn send_classified(
        &self,
        packet: T,
        ordinary: impl FnOnce(&T, Option<u64>) -> bool,
    ) -> Result<(), SendError<T>> {
        self.append(Entry::Packet(packet), |state, _, entry| {
            // Actors always wake a motion wait. All slots counted while the
            // motion timer is armed are therefore individual poses.
            state.waiting.motion().is_some_and(|batch| {
                state.frames.len() + 1 < batch.room
                    && matches!(entry, Entry::Packet(frame) if ordinary(frame, batch.own_id))
            })
        })
    }

    /// Publish consecutive poses for one connection without sharing a transport frame.
    /// Preserve the ordinary motion deadline and let a priority packet wake the writer.
    pub(super) fn send_classified_batch(
        &self,
        packets: &mut Vec<T>,
        ordinary: impl Fn(&T, Option<u64>) -> bool,
    ) -> Result<(), SendError<T>> {
        if packets.is_empty() {
            return Ok(());
        }
        let wake = {
            let mut packets = packets.drain(..);
            let mut state = self.0.lock();
            if state.closed
                && let Some(packet) = packets.next()
            {
                return Err(SendError(packet));
            }
            let gathering = state.reader.is_some()
                && state.waiting.motion().is_some_and(|batch| {
                    packets.len() < batch.room.saturating_sub(state.frames.len())
                        && packets
                            .as_slice()
                            .iter()
                            .all(|frame| ordinary(frame, batch.own_id))
                });
            state.frames.extend(packets.map(Entry::Packet));
            if gathering { None } else { state.reader.take() }
        };
        if let Some(reader) = wake {
            reader.wake();
        }
        Ok(())
    }

    /// The caller reserves the byte cost of every actor before publishing.
    #[cfg(test)]
    pub(super) fn send_actors(
        &self,
        frames: &Arc<[A]>,
        delivery: &mut super::ActorDelivery,
    ) -> Result<(), SendError<T>> {
        self.send_group(frames, None, delivery)
    }

    pub(super) fn send_group(
        &self,
        frames: &Arc<[A]>,
        spawns: Option<&Arc<Spawns<A>>>,
        delivery: &mut super::ActorDelivery,
    ) -> Result<(), SendError<T>> {
        let entry = match (frames.as_ref(), spawns) {
            ([], _) => return Ok(()),
            ([frame], _) => Entry::Packet(T::from(frame.clone())),
            (_, Some(batch)) => Entry::Spawns(Arc::clone(batch)),
            _ => Entry::Actors {
                frames: frames.clone(),
                next: 0,
            },
        };
        self.append(entry, |state, reader, entry| match state.waiting {
            Waiting::Any => delivery.defer(reader, state.frames.is_empty()),
            Waiting::Motion(_) => false,
            // A paced writer already has a timer. Another shared group cannot
            // interrupt it until the bounded queue lookahead is exhausted.
            Waiting::Gameplay => {
                matches!(entry, Entry::Spawns(_)) && state.frames.len() < SPAWN_LOOKAHEAD
            }
        })
    }

    fn append(
        &self,
        entry: Entry<T, A>,
        defer: impl FnOnce(&State<T, A>, &Waker, &Entry<T, A>) -> bool,
    ) -> Result<(), SendError<T>> {
        let wake = {
            let mut state = self.0.lock();
            if state.closed {
                return Err(SendError(match entry {
                    Entry::Packet(frame) | Entry::CollisionPush(frame) => frame,
                    Entry::Spawns(batch) => T::from(batch.frames[0].clone()),
                    Entry::Actors { frames, next } => T::from(frames[next].clone()),
                }));
            }
            let gathering = state
                .reader
                .as_ref()
                .is_some_and(|reader| defer(&state, reader, &entry));
            state.frames.push_back(entry);
            if gathering { None } else { state.reader.take() }
        };
        if let Some(reader) = wake {
            reader.wake();
        }
        Ok(())
    }
}

impl<T, A> Drop for PacketSender<T, A> {
    fn drop(&mut self) {
        if let Some(reader) = self.0.close() {
            reader.wake();
        }
    }
}

// A second pending receive would replace the only registered waker.
#[expect(clippy::needless_pass_by_ref_mut, reason = "receiving is exclusive")]
impl<T: From<A>, A: Clone> PacketReceiver<T, A> {
    pub(super) fn is_empty(&self) -> bool {
        self.0.lock().frames.is_empty()
    }

    pub(super) fn is_closed(&self) -> bool {
        self.0.lock().closed
    }

    pub(super) fn close(&mut self) {
        drop(self.0.close());
    }

    #[cfg(test)]
    pub(super) fn len(&self) -> usize {
        self.0
            .lock()
            .frames
            .iter()
            .map(|entry| match entry {
                Entry::Packet(_) | Entry::CollisionPush(_) => 1,
                Entry::Spawns(batch) => batch.frames.len(),
                Entry::Actors { frames, next } => frames.len() - next,
            })
            .sum()
    }

    pub(super) async fn recv_many(&mut self, out: &mut Vec<T>, limit: usize) -> usize {
        self.receive(out, limit, Read::Packets).await
    }

    pub(super) async fn recv_writer(
        &mut self,
        out: &mut Vec<T>,
        spawns: &mut Option<Arc<Spawns<A>>>,
    ) -> usize {
        self.receive(out, super::MAX_BATCH_PACKETS, Read::Writer(spawns))
            .await
    }

    pub(super) async fn recv_motion(
        &mut self,
        out: &mut Vec<T>,
        room: usize,
        own_id: Option<u64>,
    ) -> usize {
        self.receive(out, room, Read::Motion(MotionBatch { room, own_id }))
            .await
    }

    /// Collect frames accumulated by the deadline, even if the receive future
    /// lost the select. A new receive must never inherit the old wake policy.
    pub(super) fn finish_motion(&mut self, out: &mut Vec<T>, room: usize) {
        self.0.drain(self.0.lock(), out, room, true);
    }

    async fn receive(&mut self, out: &mut Vec<T>, limit: usize, mut read: Read<'_, A>) -> usize {
        // Register under the same lock the sender uses to append. A cancelled
        // select branch consumes no frames. Another task may poll next.
        coop::cooperative(poll_fn(|cx| {
            let mut state = self.0.lock();
            if state.frames.is_empty() && limit != 0 && !state.closed {
                state.waiting = match &read {
                    Read::Motion(batch) => Waiting::Motion(*batch),
                    _ => Waiting::Any,
                };
                if state
                    .reader
                    .as_ref()
                    .is_none_or(|reader| !reader.will_wake(cx.waker()))
                {
                    let old = state.reader.replace(cx.waker().clone());
                    drop(state);
                    drop(old);
                }
                return Poll::Pending;
            }
            if let Read::Writer(active) = &mut read
                && let Some(Entry::Spawns(batch)) = state
                    .frames
                    .pop_front_if(|entry| matches!(entry, Entry::Spawns(_)))
            {
                let mut count = batch.frames.len();
                **active = Some(batch);
                // Keep an already visible motion tail in this drain. Leave the
                // next actor group intact so it can reuse its own encoding.
                while count < limit
                    && let Some(Entry::Packet(packet)) = state
                        .frames
                        .pop_front_if(|entry| matches!(entry, Entry::Packet(_)))
                {
                    out.push(packet);
                    count += 1;
                }
                let reader = state.reader.take();
                state.waiting = Waiting::Any;
                drop(state);
                drop(reader);
                return Poll::Ready(count);
            }
            Poll::Ready(
                self.0
                    .drain(state, out, limit, !matches!(read, Read::Packets)),
            )
        }))
        .await
    }

    #[cfg(test)]
    pub(super) async fn recv(&mut self) -> Option<T> {
        let mut frame = Vec::with_capacity(1);
        self.recv_many(&mut frame, 1).await;
        frame.pop()
    }

    #[cfg(test)]
    pub(super) fn try_recv(&mut self) -> Result<T, tokio::sync::mpsc::error::TryRecvError> {
        use tokio::sync::mpsc::error::TryRecvError;
        let state = self.0.lock();
        let mut packet = Vec::with_capacity(1);
        let closed = state.closed;
        if !state.frames.is_empty() {
            self.0.drain(state, &mut packet, 1, false);
        }
        packet.pop().ok_or(if closed {
            TryRecvError::Disconnected
        } else {
            TryRecvError::Empty
        })
    }
}

impl PacketSender<super::OutgoingPacket, Bytes> {
    pub(super) fn send_collision_push(
        &self,
        frame: Bytes,
    ) -> Result<(), SendError<super::OutgoingPacket>> {
        // Wake an ordinary motion wait immediately, just like knockback.
        self.append(
            Entry::CollisionPush(super::OutgoingPacket::normal(frame)),
            |_, _, _| false,
        )
    }
}

impl PacketReceiver<super::OutgoingPacket, Bytes> {
    /// A pacing timer is optional. Do not keep sleeping when gameplay or
    /// a close is waiting behind the burst. Use the same waker as `recv_writer`
    /// so publication and registration remain atomic under the queue lock.
    pub(super) async fn gameplay_pending(&self) {
        poll_fn(|cx| {
            let mut state = self.0.lock();
            if state.closed
                || state.frames.len() > SPAWN_LOOKAHEAD
                || state
                    .frames
                    .iter()
                    .any(|item| !matches!(item, Entry::Spawns(_)))
            {
                return Poll::Ready(());
            }
            state.waiting = Waiting::Gameplay;
            if state
                .reader
                .as_ref()
                .is_none_or(|w| !w.will_wake(cx.waker()))
            {
                let previous = state.reader.replace(cx.waker().clone());
                drop(state);
                drop(previous);
            }
            Poll::Pending
        })
        .await;
    }

    /// Take one run of poses and contact pushes targeting actors older than
    /// every group it will pass, including the one held by this writer.
    /// Never cross a completion, affected ID or other gameplay packet.
    #[expect(
        clippy::needless_pass_by_ref_mut,
        reason = "only the exclusive writer can drain poses"
    )]
    pub(super) fn collect_older_poses(
        &mut self,
        out: &mut Vec<super::OutgoingPacket>,
        own_id: Option<u64>,
        current: &Spawns<Bytes>,
    ) {
        let mut state = self.0.lock();
        let reader = state.reader.take();
        state.waiting = Waiting::Any;
        let mut first_id = current.first_id;
        let mut skip = 0;
        for entry in state.frames.iter().take(SPAWN_LOOKAHEAD) {
            let Entry::Spawns(group) = entry else { break };
            first_id = first_id.min(group.first_id);
            skip += 1;
        }
        let room = super::MAX_BATCH_PACKETS.saturating_sub(out.len());
        let count = state
            .frames
            .iter()
            .skip(skip)
            .take(room)
            .take_while(|entry| {
                let target = match entry {
                    Entry::Packet(frame) => super::remote_pose_target(frame, own_id),
                    Entry::CollisionPush(frame) => super::collision_push_target(frame, own_id),
                    _ => None,
                };
                target.is_some_and(|id| id > 0 && id < first_id)
            })
            .count();
        if count > 0 {
            for entry in state.frames.drain(skip..skip + count) {
                if let Entry::Packet(frame) | Entry::CollisionPush(frame) = entry {
                    out.push(frame);
                }
            }
        }
        drop(state);
        drop(reader);
    }
}

impl<T, A> PacketReceiver<T, A> {
    fn take_unsent(&self) -> VecDeque<Entry<T, A>> {
        let (frames, reader) = {
            let mut state = self.0.lock();
            state.closed = true;
            (std::mem::take(&mut state.frames), state.reader.take())
        };
        // Completions can wake other tasks. Drop abandoned frames without the lock.
        drop(reader);
        frames
    }
}

impl<T, A> Drop for PacketReceiver<T, A> {
    fn drop(&mut self) {
        drop(self.take_unsent());
    }
}

/// A failed write or cancelled task can leave frames both in flight and in the
/// queue. Deferred game handlers hold independent reservations on the client.
pub(super) struct PendingWrites<'a> {
    pub(super) receiver: PacketReceiver<super::OutgoingPacket>,
    pub(super) packets: Vec<super::OutgoingPacket>,
    pub(super) sent: usize,
    pub(super) spawns: Option<Arc<Spawns<Bytes>>>,
    pending: &'a std::sync::atomic::AtomicUsize,
}

impl<'a> PendingWrites<'a> {
    pub(super) fn new(
        receiver: PacketReceiver<super::OutgoingPacket>,
        pending: &'a std::sync::atomic::AtomicUsize,
    ) -> Self {
        Self {
            receiver,
            packets: Vec::with_capacity(64),
            sent: 0,
            spawns: None,
            pending,
        }
    }
}

impl Drop for PendingWrites<'_> {
    fn drop(&mut self) {
        let mut abandoned: usize = self.packets[self.sent..].iter().map(|p| p.data.len()).sum();
        if let Some(batch) = &self.spawns {
            abandoned += batch.byte_len;
        }
        for entry in self.receiver.take_unsent() {
            abandoned += match entry {
                Entry::Packet(packet) | Entry::CollisionPush(packet) => packet.data.len(),
                Entry::Spawns(batch) => batch.byte_len,
                Entry::Actors { frames, next } => frames[next..].iter().map(Bytes::len).sum(),
            };
        }
        if abandoned != 0 {
            super::decrement_pending_bytes(self.pending, abandoned);
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::task::Wake;
    use std::time::Duration;

    fn channel<T>() -> (super::PacketSender<T, T>, super::PacketReceiver<T, T>) {
        super::channel()
    }

    #[derive(Default)]
    struct Counter(AtomicUsize);

    impl Wake for Counter {
        fn wake(self: Arc<Self>) {
            self.0.fetch_add(1, Ordering::Relaxed);
        }
    }

    #[tokio::test]
    async fn closed_queue_drains_in_order_and_rejects_new_frames()
    -> Result<(), Box<dyn std::error::Error>> {
        use tokio::sync::mpsc::error::TryRecvError;
        let (tx, mut rx) = channel();
        let mut frames = vec![0];
        assert_eq!(rx.try_recv(), Err(TryRecvError::Empty));
        tx.send(1)?;
        tx.send(2)?;
        tx.send(3)?;
        assert_eq!(rx.recv_many(&mut frames, 0).await, 0);
        assert_eq!(rx.len(), 3);
        rx.close();
        assert!(rx.is_closed());
        assert_eq!(tx.send(4).err().map(|err| err.0), Some(4));
        assert_eq!(rx.recv_many(&mut frames, 2).await, 2);
        assert_eq!(frames, [0, 1, 2]);
        assert_eq!(rx.try_recv()?, 3);
        assert!(rx.is_empty());
        assert_eq!(rx.recv_many(&mut frames, 1).await, 0);
        assert_eq!(rx.try_recv(), Err(TryRecvError::Disconnected));
        Ok(())
    }

    #[tokio::test]
    async fn cancellation_and_a_stale_wakeup_cannot_lose_the_next_frame()
    -> Result<(), Box<dyn std::error::Error>> {
        use std::pin::pin;
        use std::task::{Context, Waker};
        let (tx, mut rx) = channel();
        let mut frames = Vec::new();
        assert!(
            pin!(rx.recv_many(&mut frames, 2))
                .poll(&mut Context::from_waker(Waker::noop()))
                .is_pending()
        );
        tx.send(1)?;
        assert_eq!(rx.try_recv()?, 1);
        assert!(
            pin!(rx.recv_many(&mut frames, 2))
                .poll(&mut Context::from_waker(Waker::noop()))
                .is_pending()
        );
        tx.send(2)?;
        assert_eq!(rx.recv_many(&mut frames, 2).await, 1);
        assert_eq!(frames, [2]);
        Ok(())
    }

    #[test]
    fn a_burst_wakes_only_the_latest_parked_reader() -> Result<(), Box<dyn std::error::Error>> {
        use std::pin::pin;
        use std::task::{Context, Waker};

        let (tx, mut rx) = channel();
        let mut out = Vec::new();
        let first = Arc::new(Counter::default());
        let current = Arc::new(Counter::default());
        for counter in [&first, &current] {
            let waker = Waker::from(Arc::clone(counter));
            assert!(
                pin!(rx.recv_many(&mut out, 128))
                    .poll(&mut Context::from_waker(&waker))
                    .is_pending()
            );
        }
        for index in 0..128 {
            tx.send(index)?;
        }
        assert_eq!(first.0.load(Ordering::Relaxed), 0);
        assert_eq!(current.0.load(Ordering::Relaxed), 1);
        assert_eq!(rx.len(), 128);
        Ok(())
    }

    #[test]
    fn motion_wakes_at_capacity_on_urgent_frames_and_after_a_cancelled_wait()
    -> Result<(), Box<dyn std::error::Error>> {
        use std::pin::pin;
        use std::task::{Context, Poll, Waker};

        let (tx, mut rx) = channel();
        let counter = Arc::new(Counter::default());
        let waker = Waker::from(counter.clone());
        let mut cx = Context::from_waker(&waker);
        let mut out = Vec::new();
        let remote = |id: &u64, own| Some(*id) != own;
        let received = {
            let mut wait = pin!(rx.recv_motion(&mut out, 4, Some(9)));
            assert!(wait.as_mut().poll(&mut cx).is_pending());
            for id in 1..4 {
                tx.send_classified(id, remote)?;
            }
            assert_eq!(counter.0.load(Ordering::Relaxed), 0);
            tx.send_classified(4, remote)?;
            assert_eq!(counter.0.load(Ordering::Relaxed), 1);
            wait.as_mut().poll(&mut cx)
        };
        assert_eq!(received, Poll::Ready(4));
        let received = {
            let mut wait = pin!(rx.recv_motion(&mut out, 4, Some(9)));
            assert!(wait.as_mut().poll(&mut cx).is_pending());
            tx.send_classified(5, remote)?;
            tx.send_classified(9, remote)?;
            assert_eq!(counter.0.load(Ordering::Relaxed), 2);
            wait.as_mut().poll(&mut cx)
        };
        assert_eq!(received, Poll::Ready(2));
        assert!(
            pin!(rx.recv_motion(&mut out, 4, Some(9)))
                .poll(&mut cx)
                .is_pending()
        );
        let received = {
            let mut immediate = pin!(rx.recv_many(&mut out, 4));
            assert!(immediate.as_mut().poll(&mut cx).is_pending());
            tx.send_classified(6, remote)?;
            assert_eq!(counter.0.load(Ordering::Relaxed), 3);
            immediate.as_mut().poll(&mut cx)
        };
        assert_eq!(received, Poll::Ready(1));
        let received = {
            let mut wait = pin!(rx.recv_motion(&mut out, 4, Some(9)));
            assert!(wait.as_mut().poll(&mut cx).is_pending());
            tx.send_classified(7, remote)?;
            drop(tx);
            assert_eq!(counter.0.load(Ordering::Relaxed), 4);
            wait.as_mut().poll(&mut cx)
        };
        assert_eq!(received, Poll::Ready(1));
        assert_eq!(out, [1, 2, 3, 4, 5, 9, 6, 7]);
        Ok(())
    }

    #[test]
    fn pose_runs_keep_motion_waits_and_fifo_order() -> Result<(), Box<dyn std::error::Error>> {
        use std::pin::pin;
        use std::task::{Context, Poll, Waker};

        let (tx, mut rx) = channel::<u64>();
        let counter = Arc::new(Counter::default());
        let waker = Waker::from(counter.clone());
        let mut cx = Context::from_waker(&waker);
        let mut out = Vec::new();
        let remote = |actor: &u64, own| Some(*actor) != own;
        let received = {
            let mut pending = pin!(rx.recv_motion(&mut out, 5, Some(9)));
            assert_eq!(pending.as_mut().poll(&mut cx), Poll::Pending);
            tx.send_classified(1, remote)?;
            tx.send_classified_batch(&mut vec![2, 3], remote)?;
            tx.send_classified_batch(&mut vec![], remote)?;
            assert_eq!(counter.0.load(Ordering::Relaxed), 0);
            tx.send_classified_batch(&mut vec![4, 5, 6], remote)?;
            assert_eq!(counter.0.load(Ordering::Relaxed), 1);
            pending.as_mut().poll(&mut cx)
        };
        assert_eq!(received, Poll::Ready(5));
        assert_eq!(out, [1, 2, 3, 4, 5]);
        assert_eq!(rx.try_recv()?, 6);
        let received = {
            let mut pending = pin!(rx.recv_motion(&mut out, 4, Some(9)));
            assert_eq!(pending.as_mut().poll(&mut cx), Poll::Pending);
            tx.send_classified_batch(&mut vec![7, 9, 8], remote)?;
            assert_eq!(counter.0.load(Ordering::Relaxed), 2);
            pending.as_mut().poll(&mut cx)
        };
        assert_eq!(received, Poll::Ready(3));
        assert_eq!(out, [1, 2, 3, 4, 5, 7, 9, 8]);
        let received = {
            let mut writer = pin!(rx.recv_many(&mut out, 8));
            assert_eq!(writer.as_mut().poll(&mut cx), Poll::Pending);
            tx.send_classified_batch(&mut vec![10, 11], remote)?;
            assert_eq!(counter.0.load(Ordering::Relaxed), 3);
            writer.as_mut().poll(&mut cx)
        };
        assert_eq!(received, Poll::Ready(2));
        assert_eq!(out[8..], [10, 11]);
        drop(rx);
        let mut closed = vec![12, 13];
        assert!(tx.send_classified_batch(&mut closed, remote).is_err());
        assert!(closed.is_empty());
        Ok(())
    }

    #[test]
    fn a_shared_burst_interrupts_motion_before_command_exit_and_precedes_priority()
    -> Result<(), Box<dyn std::error::Error>> {
        use super::super::{ActorDelivery, OutgoingPacket, with_command_spawns};
        use bytes::Bytes;
        use std::pin::pin;
        use std::task::{Context, Poll, Waker};

        let (tx, mut rx) = super::channel::<OutgoingPacket, Bytes>();
        let counter = Arc::new(Counter::default());
        let waker = Waker::from(counter.clone());
        let mut cx = Context::from_waker(&waker);
        let mut out = Vec::new();
        let actors = [2, 3, 4].map(|n| Bytes::from(vec![n])).into();
        let (sent, mut done) = tokio::sync::oneshot::channel();
        with_command_spawns(|| -> Result<(), Box<dyn std::error::Error>> {
            let mut pending = pin!(rx.recv_motion(&mut out, 3, Some(9)));
            assert!(pending.as_mut().poll(&mut cx).is_pending());
            tx.send_classified(
                OutgoingPacket::normal(Bytes::from_static(&[1])),
                |_, own| own == Some(9),
            )?;
            assert_eq!(counter.0.load(Ordering::Relaxed), 0);
            let mut delivery = ActorDelivery::begin(3);
            tx.send_actors(&actors, &mut delivery)?;
            assert_eq!(counter.0.load(Ordering::Relaxed), 1);
            tx.send(OutgoingPacket::priority(Bytes::from_static(&[5]), sent))?;
            assert_eq!(pending.as_mut().poll(&mut cx), Poll::Ready(3));
            Ok(())
        })?;
        assert!(out.iter().map(|p| p.data[0]).eq([1, 2, 3]));
        assert_eq!(rx.try_recv()?.data[0], 4);
        assert!(done.try_recv().is_err());
        let last = rx.try_recv()?;
        assert_eq!(last.data[0], 5);
        last.completion
            .ok_or("missing completion")?
            .send(())
            .map_err(|()| "receiver dropped")?;
        done.try_recv()?;
        assert!(rx.is_empty());
        Ok(())
    }

    #[test]
    fn actor_delivery_wakes_at_capacity_and_at_command_exit()
    -> Result<(), Box<dyn std::error::Error>> {
        use super::super::spawn_wakes::{ACTORS_PER_BATCH, ActorDelivery, with_command_spawns};
        use std::pin::pin;
        use std::task::{Context, Poll, Waker};

        let (tx, mut rx) = channel();
        let counter = Arc::new(Counter::default());
        let waker = Waker::from(counter.clone());
        let mut cx = Context::from_waker(&waker);
        let mut out = Vec::new();
        with_command_spawns(|| {
            let received = {
                let mut wait = pin!(rx.recv_many(&mut out, 32));
                assert!(wait.as_mut().poll(&mut cx).is_pending());
                tx.send_actors(&[0].into(), &mut ActorDelivery::begin(1))?;
                let mut delivery = ActorDelivery::begin(usize::from(ACTORS_PER_BATCH - 1));
                tx.send_actors(&(1..ACTORS_PER_BATCH).collect(), &mut delivery)?;
                assert_eq!(counter.0.load(Ordering::Relaxed), 0);
                drop(delivery);
                assert_eq!(counter.0.load(Ordering::Relaxed), 1);
                wait.as_mut().poll(&mut cx)
            };
            assert_eq!(received, Poll::Ready(usize::from(ACTORS_PER_BATCH)));
            assert!(pin!(rx.recv_many(&mut out, 32)).poll(&mut cx).is_pending());
            let single = [10].into();
            with_command_spawns(|| tx.send_actors(&single, &mut ActorDelivery::begin(1)))?;
            assert_eq!(Arc::strong_count(&single), 1);
            assert_eq!(counter.0.load(Ordering::Relaxed), 1);
            Ok::<_, Box<dyn std::error::Error>>(())
        })?;
        assert_eq!(counter.0.load(Ordering::Relaxed), 2);
        assert_eq!(rx.try_recv()?, 10);
        assert!(out.iter().copied().eq(0..ACTORS_PER_BATCH));
        Ok(())
    }

    #[test]
    fn actor_group_is_fifo_and_cannot_partially_publish_after_close()
    -> Result<(), Box<dyn std::error::Error>> {
        let (tx, mut rx) = channel();
        let mut delivery = super::super::ActorDelivery::begin(3);
        tx.send(0)?;
        tx.send_actors(&[1, 2, 3].into(), &mut delivery)?;
        tx.send(4)?;
        rx.close();
        assert!(tx.send_actors(&[5, 6].into(), &mut delivery).is_err());
        for id in 0..5 {
            assert_eq!(rx.try_recv()?, id);
        }
        assert!(rx.is_empty());
        Ok(())
    }

    #[tokio::test]
    async fn actor_expansion_releases_the_queue_and_preserves_the_receive_boundary()
    -> Result<(), Box<dyn std::error::Error>> {
        #[derive(Clone)]
        struct Actor(u16, std::sync::Weak<super::Shared<u16, Self>>);

        impl From<Actor> for u16 {
            fn from(actor: Actor) -> Self {
                // Model a producer appending between the claim and the copy.
                // Returning zero makes a held lock fail without blocking.
                let Some(shared) = actor.1.upgrade() else {
                    return 0;
                };
                let Ok(mut state) = shared.state.try_lock() else {
                    return 0;
                };
                state.frames.push_back(super::Entry::Packet(100 + actor.0));
                actor.0
            }
        }

        let (tx, mut rx) = super::channel::<u16, Actor>();
        let mut delivery = super::super::ActorDelivery::begin(5);
        let actor = |id| Actor(id, Arc::downgrade(&tx.0));
        tx.send(0)?;
        tx.send_actors(&[actor(1), actor(2), actor(3)].into(), &mut delivery)?;
        tx.send(4)?;
        tx.send_actors(&[actor(5), actor(6)].into(), &mut delivery)?;

        let mut first = Vec::new();
        assert_eq!(rx.recv_many(&mut first, 3).await, 3);
        assert_eq!(first, [0, 1, 2]);
        let mut second = Vec::new();
        rx.finish_motion(&mut second, 16);
        assert_eq!(second, [3, 4, 5, 6, 101, 102]);
        let mut last = Vec::new();
        assert_eq!(rx.recv_many(&mut last, 16).await, 3);
        assert_eq!(last, [103, 105, 106]);
        assert!(rx.is_empty());
        Ok(())
    }

    #[tokio::test]
    async fn writer_exit_releases_inflight_and_queued_bytes_but_not_other_reservations() {
        use super::super::{ActorDelivery, MAX_BATCH_PACKETS, OutgoingPacket};
        use bytes::Bytes;

        let size = MAX_BATCH_PACKETS + 7;
        let frames: Arc<[_]> = vec![Bytes::from_static(b"abc"); size].into();
        let mut delivery = ActorDelivery::begin(size);
        for consumed in [None, Some(0), Some(11), Some(MAX_BATCH_PACKETS)] {
            let unrelated = 19;
            let pending = AtomicUsize::new(unrelated + size * 3 + 4);
            let (sender, receiver) = super::channel();
            let mut writer = super::PendingWrites::new(receiver, &pending);
            let (done, completion) = tokio::sync::oneshot::channel();
            assert!(sender.send_actors(&frames, &mut delivery).is_ok());
            assert!(
                sender
                    .send(OutgoingPacket::priority(Bytes::from_static(b"done"), done))
                    .is_ok()
            );
            if let Some(count) = consumed {
                let drained = writer
                    .receiver
                    .recv_many(&mut writer.packets, MAX_BATCH_PACKETS)
                    .await;
                assert_eq!(drained, MAX_BATCH_PACKETS);
                super::super::decrement_pending_bytes(&pending, count * 3);
                writer.sent = count;
            }
            drop(writer);
            assert!(completion.await.is_err());
            assert_eq!(pending.load(Ordering::Acquire), unrelated);
            assert_eq!(Arc::strong_count(&frames), 1);
            assert!(sender.send_actors(&frames, &mut delivery).is_err());
        }
    }

    #[tokio::test]
    async fn slow_viewer_keeps_its_own_cursor_across_frames_and_close()
    -> Result<(), Box<dyn std::error::Error>> {
        use super::super::{ActorDelivery, MAX_BATCH_PACKETS};

        let (first, mut slow) = channel::<usize>();
        let (second, mut fast) = channel::<usize>();
        let size = MAX_BATCH_PACKETS * 4;
        let frames: Arc<[_]> = (1..=size).collect();
        let mut delivery = ActorDelivery::begin(size);
        first.send(0)?;
        first.send_actors(&frames, &mut delivery)?;
        first.send(size + 1)?;
        second.send_actors(&frames, &mut delivery)?;
        assert_eq!(Arc::strong_count(&frames), 3);
        assert_eq!(slow.len(), size + 2);
        assert_eq!(slow.0.lock().frames.len(), 3);
        assert_eq!(fast.0.lock().frames.len(), 1);
        let mut out = Vec::new();
        assert_eq!(slow.recv_many(&mut out, 2).await, 2);
        assert_eq!(out, [0, 1]);
        assert_eq!(slow.len(), size);
        slow.close();
        assert!(first.send_actors(&frames, &mut delivery).is_err());

        let mut full = Vec::new();
        assert_eq!(fast.recv_many(&mut full, size * 2).await, size);
        assert!(full.iter().copied().eq(1..=size));
        assert_eq!(Arc::strong_count(&frames), 2);
        while !slow.is_empty() {
            let count = slow.recv_many(&mut out, MAX_BATCH_PACKETS).await;
            assert_eq!(count, MAX_BATCH_PACKETS);
        }
        assert_eq!(slow.recv_many(&mut out, 1).await, 0);
        assert!(out.into_iter().eq(0..=size + 1));
        assert_eq!(Arc::strong_count(&frames), 1);
        Ok(())
    }

    fn shared_group() -> Result<Arc<super::Spawns<bytes::Bytes>>, Box<dyn std::error::Error>> {
        use bytes::Bytes;
        use sculith_data::bedrock_packet::ADD_ACTOR;

        let frames: Arc<[Bytes]> = (0..96u8)
            .map(|i| {
                let mut actor = [0u8; 96];
                actor[..3].copy_from_slice(&[ADD_ACTOR as u8, 2, i + 1]);
                Bytes::copy_from_slice(&actor)
            })
            .collect();
        super::Spawns::prepare(&frames, frames.len() * 96).ok_or_else(|| "no shared spawns".into())
    }

    #[test]
    fn paced_writer_wakes_only_when_its_wait_can_finish() -> Result<(), Box<dyn std::error::Error>>
    {
        use super::super::{ActorDelivery, OutgoingPacket, with_command_spawns};
        use super::SPAWN_LOOKAHEAD;
        use bytes::Bytes;
        use std::pin::pin;
        use std::task::{Context, Waker};

        let batch = shared_group()?;
        let frames = &batch.frames;
        for stop in 0..4 {
            let (tx, rx) = super::channel::<OutgoingPacket, Bytes>();
            let counter = Arc::new(Counter::default());
            let waker = Waker::from(counter.clone());
            let mut cx = Context::from_waker(&waker);
            let mut wait = pin!(rx.gameplay_pending());
            assert!(wait.as_mut().poll(&mut cx).is_pending());
            with_command_spawns(|| -> Result<(), Box<dyn std::error::Error>> {
                for _ in 0..SPAWN_LOOKAHEAD {
                    tx.send_group(
                        frames,
                        Some(&batch),
                        &mut ActorDelivery::begin(frames.len()),
                    )?;
                }
                Ok(())
            })?;
            assert_eq!(counter.0.load(Ordering::Relaxed), 0);
            match stop {
                0 => tx.send(OutgoingPacket::normal(Bytes::from_static(&[1])))?,
                1 => tx.send_group(
                    frames,
                    Some(&batch),
                    &mut ActorDelivery::begin(frames.len()),
                )?,
                2 => tx.send_actors(frames, &mut ActorDelivery::begin(frames.len()))?,
                _ => drop(tx),
            }
            assert_eq!(counter.0.load(Ordering::Relaxed), 1);
            assert!(wait.as_mut().poll(&mut cx).is_ready());
        }
        Ok(())
    }

    #[test]
    fn cancelled_pacer_does_not_silence_an_idle_writer() -> Result<(), Box<dyn std::error::Error>> {
        use super::super::{ActorDelivery, OutgoingPacket};
        use bytes::Bytes;
        use std::pin::pin;
        use std::task::{Context, Waker};

        let (tx, mut rx) = super::channel::<OutgoingPacket, Bytes>();
        let counter = Arc::new(Counter::default());
        let waker = Waker::from(counter.clone());
        let mut cx = Context::from_waker(&waker);
        assert!(
            pin!(rx.gameplay_pending())
                .as_mut()
                .poll(&mut cx)
                .is_pending()
        );
        let mut out = Vec::new();
        let mut group = None;
        let mut wait = pin!(rx.recv_writer(&mut out, &mut group));
        assert!(wait.as_mut().poll(&mut cx).is_pending());
        let group = shared_group()?;
        tx.send_group(
            &group.frames,
            Some(&group),
            &mut ActorDelivery::begin(group.frames.len()),
        )?;
        assert_eq!(counter.0.load(Ordering::Relaxed), 1);
        assert!(wait.as_mut().poll(&mut cx).is_ready());
        Ok(())
    }

    #[test]
    fn other_frames_and_close_interrupt_pending_actor_delivery()
    -> Result<(), Box<dyn std::error::Error>> {
        use super::super::spawn_wakes::{ActorDelivery, with_command_spawns};
        use std::pin::pin;
        use std::task::{Context, Poll, Waker};

        let (tx, mut rx) = channel();
        let counter = Arc::new(Counter::default());
        let waker = Waker::from(counter.clone());
        let mut cx = Context::from_waker(&waker);
        let mut out = Vec::new();
        with_command_spawns(|| {
            let received = {
                let mut wait = pin!(rx.recv_many(&mut out, 32));
                assert!(wait.as_mut().poll(&mut cx).is_pending());
                tx.send_actors(&[1].into(), &mut ActorDelivery::begin(1))?;
                tx.send(2)?;
                assert_eq!(counter.0.load(Ordering::Relaxed), 1);
                wait.as_mut().poll(&mut cx)
            };
            assert_eq!(received, Poll::Ready(2));
            let mut wait = pin!(rx.recv_many(&mut out, 32));
            assert!(wait.as_mut().poll(&mut cx).is_pending());
            tx.send_actors(&[3].into(), &mut ActorDelivery::begin(1))?;
            drop(tx);
            assert_eq!(counter.0.load(Ordering::Relaxed), 2);
            assert_eq!(wait.as_mut().poll(&mut cx), Poll::Ready(1));
            Ok::<_, Box<dyn std::error::Error>>(())
        })?;
        assert_eq!(out, [1, 2, 3]);
        Ok(())
    }

    #[tokio::test]
    async fn sender_drop_wakes_an_empty_writer() -> Result<(), Box<dyn std::error::Error>> {
        let (tx, mut rx) = channel::<usize>();
        let writer = tokio::spawn(async move { rx.recv_many(&mut Vec::new(), 16).await });
        tokio::task::yield_now().await;
        drop(tx);
        assert_eq!(
            tokio::time::timeout(Duration::from_secs(2), writer).await??,
            0
        );
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn simultaneous_senders_preserve_per_producer_order_until_shutdown()
    -> Result<(), Box<dyn std::error::Error>> {
        let (tx, mut rx) = channel();
        let tx = Arc::new(tx);
        let mut writers = Vec::new();
        for sender in 0..4 {
            let tx = Arc::clone(&tx);
            writers.push(tokio::spawn(async move {
                for sequence in 0..512 {
                    assert!(tx.send((sender, sequence)).is_ok());
                    if sequence % 19 == 0 {
                        tokio::task::yield_now().await;
                    }
                }
            }));
        }
        drop(tx);
        let mut next = [0; 4];
        let mut frames = Vec::new();
        tokio::time::timeout(Duration::from_secs(5), async {
            while rx.recv_many(&mut frames, 61).await != 0 {
                for &(id, seq) in &frames {
                    assert_eq!(seq, next[id]);
                    next[id] += 1;
                }
                frames.clear();
            }
        })
        .await?;
        for task in writers {
            task.await?;
        }
        assert_eq!(next, [512; 4]);
        Ok(())
    }
}
