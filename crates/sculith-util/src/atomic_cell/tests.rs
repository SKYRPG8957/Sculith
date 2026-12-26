use std::{
    array,
    panic::{self, AssertUnwindSafe},
    sync::atomic::{AtomicBool, Ordering},
    thread,
};

use super::AtomicCell;

#[test]
fn values_are_never_torn() {
    let cell = AtomicCell::new([0u64; 5]);
    let done = AtomicBool::new(false);
    let readers_started = std::sync::Barrier::new(3);
    thread::scope(|scope| {
        let readers: [_; 2] = array::from_fn(|_| {
            scope.spawn(|| {
                assert_eq!(cell.load(), [0; 5]);
                readers_started.wait();
                while !done.load(Ordering::Relaxed) {
                    let value = cell.load();
                    assert_eq!(value, [value[0]; 5]);
                }
            })
        });
        readers_started.wait();
        let writers: [_; 2] = array::from_fn(|writer| {
            let cell = &cell;
            scope.spawn(move || {
                for step in 0..100_000 {
                    cell.store([step * 2 + writer as u64; 5]);
                }
            })
        });
        for writer in writers {
            assert!(writer.join().is_ok());
        }
        done.store(true, Ordering::Relaxed);
        for reader in readers {
            assert!(reader.join().is_ok(), "loaded parts of different values");
        }
    });
}

#[test]
fn updates_are_not_lost() {
    fn count<T: Copy + Eq + Sync + Send>(cell: &AtomicCell<T>, next: impl Fn(T) -> T + Sync) {
        thread::scope(|scope| {
            for _ in 0..4 {
                scope.spawn(|| {
                    for _ in 0..10_000 {
                        assert!(cell.fetch_update(|value| Some(next(value))).is_ok());
                    }
                });
            }
        });
    }
    let native = AtomicCell::new(0u64);
    count(&native, |value| value + 1);
    assert_eq!(native.load(), 40_000);

    let wide = AtomicCell::new([0u64; 3]);
    count(&wide, |value| value.map(|part| part + 1));
    assert_eq!(wide.load(), [40_000; 3]);
}

#[test]
fn exchanges_report_the_previous_value() {
    fn check<T: Copy + Default + Eq + std::fmt::Debug>(first: T, second: T) {
        let cell = AtomicCell::new(first);
        assert_eq!(cell.compare_exchange(second, T::default()), Err(first));
        assert_eq!(cell.compare_exchange(first, second), Ok(first));
        assert_eq!(cell.fetch_update(|_| None), Err(second));
        assert_eq!(cell.swap(first), second);
        assert_eq!(cell.take(), first);
        assert_eq!(cell.load(), T::default());
    }
    check(1u32, 2);
    check(Some([1u64, 2]), Some([3, 4]));
}

#[test]
fn a_failed_comparison_does_not_lock_the_cell() {
    #[derive(Clone, Copy)]
    struct Incomparable([u64; 3]);

    impl PartialEq for Incomparable {
        fn eq(&self, other: &Self) -> bool {
            assert_eq!(self.0, other.0, "these values cannot be compared");
            true
        }
    }

    impl Eq for Incomparable {}

    let cell = AtomicCell::new(Incomparable([1; 3]));
    let compare = || cell.compare_exchange(Incomparable([2; 3]), Incomparable([3; 3]));
    assert!(panic::catch_unwind(AssertUnwindSafe(compare)).is_err());
    assert!(!cell.locked.load(Ordering::Relaxed));
    assert_eq!(cell.load().0, [1; 3]);
}

#[test]
fn wide_reads_wait_for_the_writer_and_native_reads_do_not() -> Result<(), Box<dyn std::error::Error>>
{
    use std::{sync::mpsc, time::Duration};

    let wide = AtomicCell::new([1u64; 3]);
    let native = AtomicCell::new(7u32);
    const { assert!(!AtomicCell::<[u64; 3]>::IS_NATIVE) };
    // The uncontended fast path must bypass the secondary lock entirely.
    if AtomicCell::<u32>::IS_NATIVE {
        let (tx, rx) = mpsc::channel();
        thread::scope(|scope| {
            let source = &native;
            native.lock(|_| {
                scope.spawn(move || tx.send(source.load()));
                assert_eq!(rx.recv_timeout(Duration::from_secs(5)), Ok(7));
            });
        });
    }

    let (ready, started) = mpsc::channel();
    let (send, received) = mpsc::channel();
    thread::scope(|scope| -> Result<(), Box<dyn std::error::Error>> {
        wide.lock(|value| -> Result<(), Box<dyn std::error::Error>> {
            let cell = &wide;
            scope.spawn(move || {
                if ready.send(()).is_ok() {
                    let _ = send.send(cell.load());
                }
            });
            started.recv_timeout(Duration::from_secs(5))?;
            assert_eq!(
                received.recv_timeout(Duration::from_millis(25)),
                Err(mpsc::RecvTimeoutError::Timeout)
            );
            // SAFETY: the writer still owns the cell.
            unsafe { value.write([2; 3]) };
            Ok(())
        })?;
        assert_eq!(received.recv_timeout(Duration::from_secs(5))?, [2; 3]);
        Ok(())
    })
}
