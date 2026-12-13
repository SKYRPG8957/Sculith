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

struct State<T> {
    frames: VecDeque<T>,
    closed: bool,
    reader: Option<Waker>,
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
        }),
    });
    (PacketSender(Arc::clone(&shared)), PacketReceiver(shared))
}

impl<T> PacketSender<T> {
    pub(super) fn send(&self, packet: T) -> Result<(), SendError<T>> {
        let wake = {
            let mut state = self.0.lock();
            if state.closed {
                return Err(SendError(packet));
            }
            state.frames.push_back(packet);
            state.reader.take()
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
        // Register under the same lock the sender uses to append. A cancelled
        // select branch consumes no frames. Another task may poll next.
        coop::cooperative(poll_fn(|cx| {
            let mut state = self.0.lock();
            let n = state.frames.len().min(limit);
            if n == 0 && limit != 0 && !state.closed {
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
            out.extend(state.frames.drain(..n));
            // Release the space for exceptional spawn bursts before disconnect.
            if state.frames.is_empty() && state.frames.capacity() > 4 * super::MAX_BATCH_PACKETS {
                state.frames = VecDeque::new();
            }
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
    use std::time::Duration;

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
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::task::{Context, Wake, Waker};

        #[derive(Default)]
        struct Counter(AtomicUsize);
        impl Wake for Counter {
            fn wake(self: Arc<Self>) {
                self.0.fetch_add(1, Ordering::Relaxed);
            }
        }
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
