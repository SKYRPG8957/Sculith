//! A concurrent map that the server and its native plugins can use together.
//!
//! Lock implementations that keep sleeping threads in a process-wide table do not work for them.
//! A native plugin has its own copy of that table, so a thread of the server would sleep forever
//! when plugin code releases the shard it waits for.

use std::{
    borrow::Borrow,
    fmt,
    hash::{BuildHasher, Hash, RandomState},
    iter, mem,
    num::NonZero,
    ops::{Deref, DerefMut},
    sync::OnceLock,
    thread,
};

use crossbeam::utils::CachePadded;
use hashbrown::HashTable;
use lock_api::{
    MappedRwLockReadGuard, MappedRwLockWriteGuard, RwLock, RwLockReadGuard, RwLockWriteGuard,
};

use lock::RawShardLock;

mod lock;
#[cfg(test)]
mod tests;

type Table<K, V> = HashTable<(K, V)>;
type Shard<K, V> = RwLock<RawShardLock, Table<K, V>>;

/// A hash map whose entries are divided among separately locked shards.
///
/// Every guard keeps the whole shard of its entry locked. Readers get in ahead of waiting
/// writers, so a thread can read again while it holds a [`Ref`]. It must not wait for a write
/// while it holds a guard, because the entry can be in the same shard.
pub struct ShardMap<K, V, S = RandomState> {
    shards: Box<[CachePadded<Shard<K, V>>]>,
    hasher: S,
}

/// What [`ShardMap::try_get`] found without waiting.
#[derive(Debug)]
pub enum TryResult<T> {
    Present(T),
    Absent,
    Locked,
}

impl<T> TryResult<T> {
    pub fn present(self) -> Option<T> {
        match self {
            Self::Present(value) => Some(value),
            Self::Absent | Self::Locked => None,
        }
    }
}

/// Enough shards that threads working on different entries rarely meet.
fn shard_count() -> usize {
    static COUNT: OnceLock<usize> = OnceLock::new();
    *COUNT.get_or_init(|| {
        let threads = thread::available_parallelism().map_or(1, NonZero::get);
        (threads * 4).next_power_of_two()
    })
}

impl<K, V, S> ShardMap<K, V, S> {
    #[must_use]
    pub fn with_hasher(hasher: S) -> Self {
        Self {
            shards: iter::repeat_with(|| CachePadded::new(RwLock::new(HashTable::new())))
                .take(shard_count())
                .collect(),
            hasher,
        }
    }

    /// Locks one shard after the other for reading.
    pub fn shards(&self) -> impl Iterator<Item = ShardRef<'_, K, V>> {
        self.shards.iter().map(|shard| ShardRef(shard.read()))
    }

    /// Returns the first value `visit` finds. It runs while the shard of the entry is locked.
    pub fn find_map<R>(&self, mut visit: impl FnMut(&K, &V) -> Option<R>) -> Option<R> {
        self.shards()
            .find_map(|shard| shard.iter().find_map(|(key, value)| visit(key, value)))
    }

    /// Whether `check` agrees for every entry. It runs while the shard of the entry is locked.
    pub fn all(&self, mut check: impl FnMut(&K, &V) -> bool) -> bool {
        self.shards()
            .all(|shard| shard.iter().all(|(key, value)| check(key, value)))
    }

    /// Collects the values `visit` finds. It runs while the shard of the entry is locked.
    pub fn filter_map<R>(&self, mut visit: impl FnMut(&K, &V) -> Option<R>) -> Vec<R> {
        let mut found = Vec::new();
        for shard in self.shards() {
            found.extend(shard.iter().filter_map(|(key, value)| visit(key, value)));
        }
        found
    }

    /// Collects the keys at the time each shard is visited.
    pub fn keys(&self) -> Vec<K>
    where
        K: Clone,
    {
        self.filter_map(|key, _| Some(key.clone()))
    }

    pub fn len(&self) -> usize {
        self.shards.iter().map(|shard| shard.read().len()).sum()
    }

    pub fn is_empty(&self) -> bool {
        self.shards.iter().all(|shard| shard.read().is_empty())
    }

    pub fn capacity(&self) -> usize {
        self.shards
            .iter()
            .map(|shard| shard.read().capacity())
            .sum()
    }

    pub fn clear(&self) {
        for shard in &self.shards {
            shard.write().clear();
        }
    }

    pub fn retain(&self, mut keep: impl FnMut(&K, &mut V) -> bool) {
        for shard in &self.shards {
            shard.write().retain(|(key, value)| keep(key, value));
        }
    }

    fn shard(&self, hash: u64) -> &Shard<K, V> {
        // The table of the shard tells entries apart by the upper 7 bits.
        let index = (hash << 7).unbounded_shr(u64::BITS - self.shards.len().ilog2());
        &self.shards[index as usize]
    }
}

impl<K: Eq + Hash, V, S: BuildHasher> ShardMap<K, V, S> {
    pub fn get<Q: Eq + Hash + ?Sized>(&self, key: &Q) -> Option<Ref<'_, K, V>>
    where
        K: Borrow<Q>,
    {
        let hash = self.hasher.hash_one(key);
        Ref::find(self.shard(hash).read(), hash, key)
    }

    /// Like [`Self::get`], but gives up instead of waiting for a writer.
    pub fn try_get<Q: Eq + Hash + ?Sized>(&self, key: &Q) -> TryResult<Ref<'_, K, V>>
    where
        K: Borrow<Q>,
    {
        let hash = self.hasher.hash_one(key);
        self.shard(hash)
            .try_read()
            .map_or(TryResult::Locked, |shard| {
                Ref::find(shard, hash, key).map_or(TryResult::Absent, TryResult::Present)
            })
    }

    pub fn get_mut<Q: Eq + Hash + ?Sized>(&self, key: &Q) -> Option<RefMut<'_, K, V>>
    where
        K: Borrow<Q>,
    {
        let hash = self.hasher.hash_one(key);
        RwLockWriteGuard::try_map(self.shard(hash).write(), |shard| {
            shard.find_mut(hash, |(stored, _)| stored.borrow() == key)
        })
        .ok()
        .map(RefMut)
    }

    pub fn contains_key<Q: Eq + Hash + ?Sized>(&self, key: &Q) -> bool
    where
        K: Borrow<Q>,
    {
        self.get(key).is_some()
    }

    /// Stores `value` and returns the one it replaces.
    pub fn insert(&self, key: K, value: V) -> Option<V> {
        match self.entry(key) {
            Entry::Occupied(mut entry) => Some(mem::replace(entry.get_mut(), value)),
            Entry::Vacant(entry) => {
                entry.insert(value);
                None
            }
        }
    }

    pub fn remove<Q: Eq + Hash + ?Sized>(&self, key: &Q) -> Option<(K, V)>
    where
        K: Borrow<Q>,
    {
        self.remove_if(key, |_, _| true)
    }

    /// Removes the entry of `key` if `condition` agrees.
    pub fn remove_if<Q: Eq + Hash + ?Sized>(
        &self,
        key: &Q,
        condition: impl FnOnce(&K, &V) -> bool,
    ) -> Option<(K, V)>
    where
        K: Borrow<Q>,
    {
        let hash = self.hasher.hash_one(key);
        let mut shard = self.shard(hash).write();
        let entry = shard
            .find_entry(hash, |(stored, _)| stored.borrow() == key)
            .ok()?;
        let (key, value) = entry.get();
        condition(key, value).then(|| entry.remove().0)
    }

    /// Locks the shard of `key` for changing the entry.
    pub fn entry(&self, key: K) -> Entry<'_, K, V, S> {
        let hash = self.hasher.hash_one(&key);
        self.entry_in(self.shard(hash).write(), hash, key)
    }

    /// Like [`Self::entry`], but gives up instead of waiting.
    pub fn try_entry(&self, key: K) -> Option<Entry<'_, K, V, S>> {
        let hash = self.hasher.hash_one(&key);
        let shard = self.shard(hash).try_write()?;
        Some(self.entry_in(shard, hash, key))
    }

    fn entry_in<'a>(
        &'a self,
        shard: RwLockWriteGuard<'a, RawShardLock, Table<K, V>>,
        hash: u64,
        key: K,
    ) -> Entry<'a, K, V, S> {
        match shard.find_bucket_index(hash, |(stored, _)| *stored == key) {
            Some(index) => Entry::Occupied(OccupiedEntry { shard, index }),
            None => Entry::Vacant(VacantEntry {
                shard,
                hash,
                key,
                hasher: &self.hasher,
            }),
        }
    }

    pub fn shrink_to_fit(&self) {
        for shard in &self.shards {
            shard
                .write()
                .shrink_to_fit(|(key, _)| self.hasher.hash_one(key));
        }
    }
}

impl<K, V, S: Default> Default for ShardMap<K, V, S> {
    fn default() -> Self {
        Self::with_hasher(S::default())
    }
}

impl<K, V> ShardMap<K, V> {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }
}

impl<K: Clone, V: Clone, S: Clone> Clone for ShardMap<K, V, S> {
    fn clone(&self) -> Self {
        Self {
            shards: self
                .shards
                .iter()
                .map(|shard| CachePadded::new(RwLock::new(shard.read().clone())))
                .collect(),
            hasher: self.hasher.clone(),
        }
    }
}

impl<K: fmt::Debug, V: fmt::Debug, S> fmt::Debug for ShardMap<K, V, S> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mut map = f.debug_map();
        for shard in self.shards() {
            map.entries(shard.iter());
        }
        map.finish()
    }
}

/// Keeps one shard locked for reading.
pub struct ShardRef<'a, K, V>(RwLockReadGuard<'a, RawShardLock, Table<K, V>>);

impl<K, V> ShardRef<'_, K, V> {
    #[must_use]
    pub fn len(&self) -> usize {
        self.0.len()
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    pub fn iter(&self) -> impl Iterator<Item = (&K, &V)> {
        self.0.iter().map(|(key, value)| (key, value))
    }
}

/// An entry that stays locked for reading.
pub struct Ref<'a, K, V>(MappedRwLockReadGuard<'a, RawShardLock, (K, V)>);

impl<'a, K, V> Ref<'a, K, V> {
    fn find<Q: Eq + ?Sized>(
        shard: RwLockReadGuard<'a, RawShardLock, Table<K, V>>,
        hash: u64,
        key: &Q,
    ) -> Option<Self>
    where
        K: Borrow<Q>,
    {
        RwLockReadGuard::try_map(shard, |shard| {
            shard.find(hash, |(stored, _)| stored.borrow() == key)
        })
        .ok()
        .map(Self)
    }

    #[must_use]
    pub fn key(&self) -> &K {
        &self.0.0
    }

    #[must_use]
    pub fn value(&self) -> &V {
        &self.0.1
    }
}

impl<K, V> Deref for Ref<'_, K, V> {
    type Target = V;

    fn deref(&self) -> &V {
        self.value()
    }
}

/// An entry that stays locked for changing its value.
pub struct RefMut<'a, K, V>(MappedRwLockWriteGuard<'a, RawShardLock, (K, V)>);

impl<K, V> Deref for RefMut<'_, K, V> {
    type Target = V;

    fn deref(&self) -> &V {
        &self.0.1
    }
}

impl<K, V> DerefMut for RefMut<'_, K, V> {
    fn deref_mut(&mut self) -> &mut V {
        &mut self.0.1
    }
}

/// The place of a key in a shard that stays locked for writing.
pub enum Entry<'a, K, V, S = RandomState> {
    Occupied(OccupiedEntry<'a, K, V>),
    Vacant(VacantEntry<'a, K, V, S>),
}

impl<'a, K: Hash, V, S: BuildHasher> Entry<'a, K, V, S> {
    pub fn or_insert(self, value: V) -> RefMut<'a, K, V> {
        self.or_insert_with(|| value)
    }

    pub fn or_insert_with(self, value: impl FnOnce() -> V) -> RefMut<'a, K, V> {
        match self {
            Self::Occupied(entry) => entry.into_ref(),
            Self::Vacant(entry) => entry.insert(value()),
        }
    }

    pub fn or_default(self) -> RefMut<'a, K, V>
    where
        V: Default,
    {
        self.or_insert_with(V::default)
    }
}

pub struct OccupiedEntry<'a, K, V> {
    shard: RwLockWriteGuard<'a, RawShardLock, Table<K, V>>,
    /// Bucket of the entry. It stays valid because only this guard can change the shard.
    index: usize,
}

impl<'a, K, V> OccupiedEntry<'a, K, V> {
    #[must_use]
    pub fn get(&self) -> &V {
        // SAFETY: `index` is the occupied bucket found under this guard.
        &unsafe { self.shard.get_bucket_unchecked(self.index) }.1
    }

    pub fn get_mut(&mut self) -> &mut V {
        // SAFETY: `index` is the occupied bucket found under this guard.
        &mut unsafe { self.shard.get_bucket_unchecked_mut(self.index) }.1
    }

    #[must_use]
    pub fn into_ref(self) -> RefMut<'a, K, V> {
        RefMut(RwLockWriteGuard::map(self.shard, |shard| {
            // SAFETY: `index` is the occupied bucket found under this guard.
            unsafe { shard.get_bucket_unchecked_mut(self.index) }
        }))
    }

    #[expect(
        clippy::must_use_candidate,
        reason = "the entry is often not needed anymore"
    )]
    pub fn remove(mut self) -> (K, V) {
        // SAFETY: `index` is the occupied bucket found under this guard.
        unsafe { self.shard.get_bucket_entry_unchecked(self.index) }
            .remove()
            .0
    }
}

pub struct VacantEntry<'a, K, V, S = RandomState> {
    shard: RwLockWriteGuard<'a, RawShardLock, Table<K, V>>,
    hash: u64,
    key: K,
    hasher: &'a S,
}

impl<'a, K: Hash, V, S: BuildHasher> VacantEntry<'a, K, V, S> {
    pub fn insert(self, value: V) -> RefMut<'a, K, V> {
        RefMut(RwLockWriteGuard::map(self.shard, |shard| {
            shard
                .insert_unique(self.hash, (self.key, value), |(key, _)| {
                    self.hasher.hash_one(key)
                })
                .into_mut()
        }))
    }
}
