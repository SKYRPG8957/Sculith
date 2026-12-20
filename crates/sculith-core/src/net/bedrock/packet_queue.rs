//! One writer drains each connection. Producers only wake a parked writer.
//! The byte budget is reserved before sending a packet. A single queue lock
//! covers a full drain and the transition to waiting for the next burst.

use std::{
    collections::VecDeque,
    future::poll_fn,
    sync::{Arc, Mutex, MutexGuard},
    task::{Poll, Waker},
};

use tokio::{sync::mpsc::error::SendError, task::coop};

#[derive(Clone, Copy)]
struct MotionBatch {
    room: usize,
    own_id: Option<u64>,
}

struct State<T> {
    frames: VecDeque<T>,
    closed: bool,
    reader: Option<Waker>,
    motion: Option<MotionBatch>,
}

impl<T> State<T> {
    fn drain(&mut self, out: &mut Vec<T>, limit: usize) -> (usize, Option<Waker>) {
        let n = self.frames.len().min(limit);
        out.extend(self.frames.drain(..n));
        // Release space for exceptional spawn bursts before disconnect.
        if self.frames.is_empty() && self.frames.capacity() > 4 * super::MAX_BATCH_PACKETS {
            self.frames = VecDeque::new();
        }
        self.motion = None;
        (n, self.reader.take())
    }
}

struct Shared<T> {
    state: Mutex<State<T>>,
}

impl<T> Shared<T> {
    fn lock(&self) -> MutexGuard<'_, State<T>> {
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

// The client owns the only sender. Producers share the client by reference.
pub(super) struct PacketSender<T>(Arc<Shared<T>>);
pub(super) struct PacketReceiver<T>(Arc<Shared<T>>);

pub(super) fn channel<T>() -> (PacketSender<T>, PacketReceiver<T>) {
    let shared = Arc::new(Shared {
        state: Mutex::new(State {
            frames: VecDeque::new(),
            closed: false,
            reader: None,
            motion: None,
        }),
    });
    (PacketSender(Arc::clone(&shared)), PacketReceiver(shared))
}

impl<T> PacketSender<T> {
    #[cfg(test)]
    pub(super) fn send(&self, packet: T) -> Result<(), SendError<T>> {
        self.send_classified(packet, |_, _| false)
    }

    pub(super) fn send_classified(
        &self,
        packet: T,
        ordinary: impl FnOnce(&T, Option<u64>) -> bool,
    ) -> Result<(), SendError<T>> {
        self.append(packet, std::iter::empty(), |state, _, frame| {
            // A motion timer is already armed. Wake immediately on other input.
            state.motion.is_some_and(|batch| {
                state.frames.len() + 1 < batch.room && ordinary(frame, batch.own_id)
            })
        })
    }

    /// Append one ordered spawn group atomically. The caller has reserved the
    /// bytes for the whole group and will roll them back if the queue closed.
    pub(super) fn send_actors(
        &self,
        packets: impl IntoIterator<Item = T>,
        delivery: &mut super::ActorDelivery,
    ) -> Result<(), SendError<T>> {
        let mut packets = packets.into_iter();
        let Some(first) = packets.next() else {
            return Ok(());
        };
        self.append(first, packets, |state, reader, _| {
            state.motion.is_none() && delivery.defer(reader, state.frames.is_empty())
        })
    }

    fn append(
        &self,
        packet: T,
        rest: impl Iterator<Item = T>,
        defer: impl FnOnce(&State<T>, &Waker, &T) -> bool,
    ) -> Result<(), SendError<T>> {
        let wake = {
            let mut state = self.0.lock();
            if state.closed {
                return Err(SendError(packet));
            }
            let gathering = state
                .reader
                .as_ref()
                .is_some_and(|reader| defer(&state, reader, &packet));
            state.frames.push_back(packet);
            state.frames.extend(rest);
            if gathering { None } else { state.reader.take() }
        };
        if let Some(reader) = wake {
            reader.wake();
        }
        Ok(())
    }
}

impl<T> Drop for PacketSender<T> {
    fn drop(&mut self) {
        if let Some(reader) = self.0.close() {
            reader.wake();
        }
    }
}

// A second pending receive would replace the only registered waker.
#[expect(clippy::needless_pass_by_ref_mut, reason = "receiving is exclusive")]
impl<T> PacketReceiver<T> {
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
        self.0.lock().frames.len()
    }

    pub(super) async fn recv_many(&mut self, out: &mut Vec<T>, limit: usize) -> usize {
        self.receive(out, limit, None).await
    }

    pub(super) async fn recv_motion(
        &mut self,
        out: &mut Vec<T>,
        room: usize,
        own_id: Option<u64>,
    ) -> usize {
        self.receive(out, room, Some(MotionBatch { room, own_id }))
            .await
    }

    /// Collect frames accumulated by the deadline, even if the receive future
    /// lost the select. A new receive must never inherit the old wake policy.
    pub(super) fn finish_motion(&mut self, out: &mut Vec<T>, room: usize) {
        let (_, old) = self.0.lock().drain(out, room);
        drop(old);
    }

    async fn receive(
        &mut self,
        out: &mut Vec<T>,
        limit: usize,
        motion: Option<MotionBatch>,
    ) -> usize {
        // Register under the same lock the sender uses to append. A cancelled
        // select branch consumes no frames. Another task may poll next.
        coop::cooperative(poll_fn(|cx| {
            let mut state = self.0.lock();
            if state.frames.is_empty() && limit != 0 && !state.closed {
                state.motion = motion;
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
            let (n, old) = state.drain(out, limit);
            drop(state);
            drop(old);
            Poll::Ready(n)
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
        let mut state = self.0.lock();
        state.frames.pop_front().ok_or(if state.closed {
            TryRecvError::Disconnected
        } else {
            TryRecvError::Empty
        })
    }
}

impl<T> Drop for PacketReceiver<T> {
    fn drop(&mut self) {
        let remaining = {
            let mut state = self.0.lock();
            state.closed = true;
            (std::mem::take(&mut state.frames), state.reader.take())
        };
        // Completions can wake other tasks. Drop abandoned frames without the lock.
        drop(remaining);
    }
}

#[cfg(test)]
mod tests {
    use super::channel;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::task::Wake;
    use std::time::Duration;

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
                tx.send_actors([0], &mut ActorDelivery::begin(1))?;
                let mut delivery = ActorDelivery::begin(usize::from(ACTORS_PER_BATCH - 1));
                tx.send_actors(1..ACTORS_PER_BATCH, &mut delivery)?;
                assert_eq!(counter.0.load(Ordering::Relaxed), 0);
                drop(delivery);
                assert_eq!(counter.0.load(Ordering::Relaxed), 1);
                wait.as_mut().poll(&mut cx)
            };
            assert_eq!(received, Poll::Ready(usize::from(ACTORS_PER_BATCH)));
            assert!(pin!(rx.recv_many(&mut out, 32)).poll(&mut cx).is_pending());
            with_command_spawns(|| tx.send_actors([10], &mut ActorDelivery::begin(1)))?;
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
        tx.send_actors([1, 2, 3], &mut delivery)?;
        tx.send(4)?;
        rx.close();
        assert!(tx.send_actors([5, 6], &mut delivery).is_err());
        for id in 0..5 {
            assert_eq!(rx.try_recv()?, id);
        }
        assert!(rx.is_empty());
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
                tx.send_actors([1], &mut ActorDelivery::begin(1))?;
                tx.send(2)?;
                assert_eq!(counter.0.load(Ordering::Relaxed), 1);
                wait.as_mut().poll(&mut cx)
            };
            assert_eq!(received, Poll::Ready(2));
            let mut wait = pin!(rx.recv_many(&mut out, 32));
            assert!(wait.as_mut().poll(&mut cx).is_pending());
            tx.send_actors([3], &mut ActorDelivery::begin(1))?;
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
