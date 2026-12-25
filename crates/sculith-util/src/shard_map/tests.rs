use std::{
    collections::HashMap,
    ptr,
    sync::mpsc,
    thread,
    time::{Duration, Instant},
};

use lock_api::RawRwLock;

use super::{Entry, ShardMap, TryResult, lock::RawShardLock};

#[expect(
    clippy::duplicate_mod,
    dead_code,
    reason = "a native plugin links its own copy of this code, which shares locks but no statics"
)]
#[path = "lock.rs"]
mod plugin;

const fn as_plugin(lock: &RawShardLock) -> &plugin::RawShardLock {
    // SAFETY: both types come from the same source and have the C layout.
    unsafe { &*ptr::from_ref(lock).cast() }
}

const PATIENCE: Duration = Duration::from_secs(20);

/// Runs `wait` on another thread, calls `release` once that thread `sleeps` and expects `wait` to
/// return.
fn assert_wakes(
    wait: impl FnOnce() + Send + 'static,
    sleeps: impl Fn() -> bool,
    release: impl FnOnce(),
) {
    let (done, finished) = mpsc::channel();
    thread::spawn(move || {
        wait();
        done.send(())
    });
    let start = Instant::now();
    while !sleeps() {
        assert!(finished.try_recv().is_err(), "did not wait for the lock");
        assert!(start.elapsed() < PATIENCE, "never went to sleep");
        thread::yield_now();
    }
    release();
    assert_eq!(
        finished.recv_timeout(PATIENCE),
        Ok(()),
        "still asleep after the lock was released"
    );
}

#[test]
fn a_plugin_and_the_server_wake_each_other() {
    fn check(
        hold: impl FnOnce(&'static RawShardLock),
        wait: impl FnOnce(&'static RawShardLock) + Send + 'static,
        release: impl FnOnce(&'static RawShardLock),
    ) {
        // A thread that was woken leaves the mark of a sleeper behind, so each case gets a lock.
        let lock: &'static RawShardLock = Box::leak(Box::new(RawShardLock::INIT));
        hold(lock);
        assert_wakes(move || wait(lock), || lock.has_sleepers(), || release(lock));
    }

    // SAFETY: every case releases what it holds.
    unsafe {
        check(
            |lock| as_plugin(lock).lock_shared(),
            RawRwLock::lock_exclusive,
            |lock| as_plugin(lock).unlock_shared(),
        );
        check(
            |lock| as_plugin(lock).lock_exclusive(),
            RawRwLock::lock_shared,
            |lock| as_plugin(lock).unlock_exclusive(),
        );
        check(
            RawRwLock::lock_shared,
            |lock| as_plugin(lock).lock_exclusive(),
            |lock| lock.unlock_shared(),
        );
        check(
            RawRwLock::lock_exclusive,
            |lock| as_plugin(lock).lock_shared(),
            |lock| lock.unlock_exclusive(),
        );
    }
}

#[test]
fn a_reader_can_read_again_while_a_writer_waits() {
    let map: &'static ShardMap<i32, i32> = Box::leak(Box::default());
    map.insert(1, 10);
    let first = map.get(&1);
    assert_wakes(
        || *map.entry(1).or_default() += 1,
        || {
            map.shards.iter().any(|shard| {
                // SAFETY: this only looks at the lock.
                unsafe { shard.raw() }.has_sleepers()
            })
        },
        || {
            assert_eq!(map.get(&1).as_deref(), Some(&10));
            drop(first);
        },
    );
    assert_eq!(map.get(&1).as_deref(), Some(&11));
}

#[test]
fn trying_never_waits() {
    let map = ShardMap::new();
    map.insert(1, 10);

    let reader = map.get(&1);
    assert_eq!(map.try_get(&1).present().as_deref(), Some(&10));
    assert!(map.try_entry(1).is_none());
    drop(reader);

    let writer = map.get_mut(&1);
    assert!(matches!(map.try_get(&1), TryResult::Locked));
    assert!(map.try_entry(1).is_none());
    drop(writer);

    map.remove(&1);
    assert!(matches!(map.try_get(&1), TryResult::Absent));
    assert!(matches!(map.try_entry(1), Some(Entry::Vacant(_))));
}

#[test]
fn behaves_like_a_hash_map() {
    let map = ShardMap::new();
    let mut model = HashMap::new();
    let mut random = 1u32;
    for step in 0..20_000u32 {
        random = random.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
        let key = random >> 22;
        match random >> 8 & 7 {
            0..=2 => assert_eq!(map.insert(key, step), model.insert(key, step)),
            3 => assert_eq!(map.remove(&key), model.remove_entry(&key)),
            4 => {
                let even = |value: &u32| value.is_multiple_of(2);
                let removed = model.get(&key).is_some_and(even);
                assert_eq!(
                    map.remove_if(&key, |_, value| even(value)).is_some(),
                    removed
                );
                if removed {
                    model.remove(&key);
                }
            }
            5 => {
                let expected = *model
                    .entry(key)
                    .and_modify(|value| *value += 1)
                    .or_insert(step);
                match map.entry(key) {
                    Entry::Occupied(mut entry) => {
                        *entry.get_mut() += 1;
                        assert_eq!(*entry.get(), expected);
                    }
                    Entry::Vacant(entry) => assert_eq!(*entry.insert(step), expected),
                }
            }
            6 => {
                if let Entry::Occupied(entry) = map.entry(key) {
                    assert_eq!(Some(entry.remove()), model.remove_entry(&key));
                }
            }
            _ => assert_eq!(map.get(&key).as_deref(), model.get(&key)),
        }
        if step % 5000 == 4999 {
            map.retain(|key, _| !key.is_multiple_of(3));
            model.retain(|key, _| !key.is_multiple_of(3));
            map.shrink_to_fit();
        }
    }

    let copy = map.clone();
    map.clear();
    assert!(map.is_empty());
    assert_eq!(copy.len(), model.len());
    let entries: HashMap<_, _> = copy
        .filter_map(|&key, &value| Some((key, value)))
        .into_iter()
        .collect();
    assert_eq!(entries, model);
}

#[test]
fn threads_do_not_lose_updates() {
    let map = ShardMap::new();
    thread::scope(|scope| {
        for _ in 0..4 {
            scope.spawn(|| {
                for step in 0..20_000 {
                    *map.entry(step % 64).or_insert(0) += 1;
                    assert!(map.get(&(step % 64)).is_some_and(|count| *count > 0));
                }
            });
        }
    });
    assert_eq!(
        map.filter_map(|_, count| Some(*count)).iter().sum::<i32>(),
        80_000
    );
}
