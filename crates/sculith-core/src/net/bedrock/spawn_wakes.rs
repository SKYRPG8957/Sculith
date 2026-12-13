//! Group notifications for already queued actors in synchronous commands.
//! Frames and their byte reservations are published immediately. Each writer
//! keeps its original waker so a different packet or close can wake it first.

use std::cell::Cell;
use std::task::Waker;

pub(super) const ACTORS_PER_BATCH: u8 = 8;
const MAX_WAITING_WRITERS: usize = 256;

#[derive(Default)]
struct Batch {
    actors: usize,
    writers: Vec<Waker>,
}

impl Batch {
    fn flush(&mut self) {
        self.actors = 0;
        for waker in self.writers.drain(..) {
            waker.wake();
        }
    }
}

thread_local! {
    static COMMAND: Cell<Option<Batch>> = const { Cell::new(None) };
}

/// Nested commands retain the outer dispatch boundary.
pub fn with_command_spawns<R>(run: impl FnOnce() -> R) -> R {
    struct End;
    impl Drop for End {
        fn drop(&mut self) {
            if let Some(mut batch) = COMMAND.take() {
                batch.flush();
            }
        }
    }

    if let Some(batch) = COMMAND.take() {
        COMMAND.set(Some(batch));
        return run();
    }
    COMMAND.set(Some(Batch::default()));
    let _end = End;
    run()
}

/// Covers the synchronous, observer-free fanout of one or more actors.
pub struct ActorDelivery {
    batch: Option<Batch>,
    // Only the thread that owns the command may restore its batch.
    thread: std::marker::PhantomData<*const ()>,
}

impl ActorDelivery {
    pub fn begin(count: usize) -> Self {
        let mut batch = COMMAND.take();
        if let Some(pending) = &mut batch {
            pending.actors = pending.actors.saturating_add(count);
        }
        Self {
            batch,
            thread: std::marker::PhantomData,
        }
    }

    pub(super) fn defer(&mut self, writer: &Waker, first: bool) -> bool {
        let Some(batch) = &mut self.batch else {
            return false;
        };
        // A parked reader with a nonempty queue has already been registered
        // or woken. The queue lock prevents a new registration mid-append.
        if first {
            if batch.writers.len() >= MAX_WAITING_WRITERS {
                return false;
            }
            batch.writers.push(writer.clone());
        }
        true
    }
}

impl Drop for ActorDelivery {
    fn drop(&mut self) {
        if let Some(mut batch) = self.batch.take() {
            if batch.actors >= usize::from(ACTORS_PER_BATCH) {
                batch.flush();
            }
            COMMAND.set(Some(batch));
        }
    }
}
