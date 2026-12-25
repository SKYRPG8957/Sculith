use std::{
    ptr,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    thread,
};

use crate::arc_cell::ArcCell;

#[expect(
    clippy::duplicate_mod,
    dead_code,
    reason = "a native plugin links its own copy of this code, which shares cells but no statics"
)]
#[path = "../arc_cell.rs"]
mod plugin;

fn as_plugin<T>(cell: &ArcCell<T>) -> &plugin::ArcCell<T> {
    // SAFETY: both types come from the same source and are transparent over the same field.
    unsafe { &*ptr::from_ref(cell).cast() }
}

#[test]
fn replacing_a_value_across_the_plugin_boundary_keeps_it_for_its_readers() {
    let cell = ArcCell::from_pointee("first");
    let server_guard = cell.load();
    let first = Arc::downgrade(&server_guard);

    as_plugin(&cell).store(Arc::new("second"));
    assert_eq!(first.strong_count(), 1, "the plugin freed a value in use");
    assert_eq!(**server_guard, "first");

    let plugin_guard = as_plugin(&cell).load();
    let second = Arc::downgrade(&plugin_guard);
    cell.store(Arc::new("third"));
    assert_eq!(second.strong_count(), 1, "the server freed a value in use");
    assert_eq!(**plugin_guard, "second");

    drop((server_guard, plugin_guard));
    assert_eq!((first.strong_count(), second.strong_count()), (0, 0));
    assert_eq!(*cell.load_full(), "third");
}

#[test]
fn only_an_unread_value_is_handed_back_alone() {
    let cell = ArcCell::from_pointee(1);
    let previous = cell.swap(Arc::new(2));
    assert_eq!(Arc::into_inner(previous), Some(1));

    let guards = [cell.load(), cell.load()];
    let previous = cell.rcu(|value| **value + 1);
    assert_eq!(Arc::strong_count(&previous), 3);
    drop(guards);
    assert_eq!(Arc::into_inner(previous), Some(2));
    assert_eq!(**cell.load(), 3);
}

#[test]
fn guards_of_a_reinstalled_value_balance() {
    let cell = ArcCell::from_pointee(7);
    let value = cell.load_full();
    let before = cell.load();
    // Leaves the value in place, like an update that turns out to change nothing.
    drop(cell.rcu(Arc::clone));
    let after = cell.load();
    drop(before);
    cell.store(Arc::new(8));
    cell.store(value.clone());
    assert_eq!(**after, 7);
    drop(after);
    assert_eq!(Arc::strong_count(&value), 2);
    drop(cell);
    assert_eq!(Arc::into_inner(value), Some(7));
}

#[test]
fn more_guards_than_the_count_can_hold() {
    let cell = ArcCell::from_pointee(1);
    let value = cell.load_full();
    let guards: Vec<_> = (0..=usize::from(u16::MAX)).map(|_| cell.load()).collect();
    cell.store(Arc::new(2));
    assert_eq!(Arc::strong_count(&value), guards.len() + 1);
    assert!(guards.iter().all(|guard| ***guard == 1));
    drop(guards);
    assert_eq!(Arc::into_inner(value), Some(1));
    assert_eq!(**cell.load(), 2);
}

struct Update {
    number: usize,
    check: usize,
    live: Arc<AtomicUsize>,
}

impl Update {
    fn new(number: usize, live: &Arc<AtomicUsize>) -> Self {
        live.fetch_add(1, Ordering::Relaxed);
        Self {
            number,
            check: !number,
            live: Arc::clone(live),
        }
    }

    fn next(&self) -> Self {
        Self::new(self.read() + 1, &self.live)
    }

    fn read(&self) -> usize {
        assert_eq!(self.check, !self.number, "read a value after it was freed");
        self.number
    }
}

impl Drop for Update {
    fn drop(&mut self) {
        self.read();
        self.check = self.number;
        self.live.fetch_sub(1, Ordering::Relaxed);
    }
}

#[test]
fn both_copies_update_one_cell_without_losing_values() {
    const UPDATES: usize = 20_000;
    let live = Arc::new(AtomicUsize::new(0));
    let cell = ArcCell::from_pointee(Update::new(0, &live));
    thread::scope(|scope| {
        scope.spawn(|| (0..UPDATES).for_each(|_| drop(cell.rcu(|value| value.next()))));
        scope.spawn(|| {
            let cell = as_plugin(&cell);
            (0..UPDATES).for_each(|_| drop(cell.rcu(|value| value.next())));
        });
        scope.spawn(|| {
            let mut held = cell.load();
            while held.read() < UPDATES * 2 {
                let next = cell.load();
                assert!(held.read() <= next.read());
                held = next;
            }
        });
        scope.spawn(|| {
            let cell = as_plugin(&cell);
            while cell.load().read() < UPDATES * 2 {
                cell.load_full().read();
            }
        });
    });
    assert_eq!(cell.load().read(), UPDATES * 2);
    assert_eq!(live.load(Ordering::Relaxed), 1);
    drop(cell);
    assert_eq!(live.load(Ordering::Relaxed), 0);
}
