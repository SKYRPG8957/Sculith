use std::cell::RefCell;
use std::collections::VecDeque;
use std::ops::{Deref, DerefMut};

pub use sculith_util::noise::volume::DensityVolume;

const BUFFER_SIZE_INCREMENT: usize = 16;
const MAX_REUSE_SIZE_FACTOR: usize = 2;
// This limits only idle allocations; active worldgen buffers are unchanged.
const MAX_IDLE_BUFFERS: usize = 128;
const MAX_IDLE_VALUES: usize = 8 * 1024 * 1024 / std::mem::size_of::<f32>();

thread_local! {
    static DENSITY_BUFFER_POOL: RefCell<DensityBufferPool> =
        const { RefCell::new(DensityBufferPool::new()) };
}

struct DensityBufferPool {
    // Oldest idle allocation first. Reuse still picks the smallest eligible size.
    buffers: VecDeque<Box<[f32]>>,
    idle_values: usize,
}

impl DensityBufferPool {
    const fn new() -> Self {
        Self {
            buffers: VecDeque::new(),
            idle_values: 0,
        }
    }

    fn take_best(&mut self, min_capacity: usize) -> Option<Box<[f32]>> {
        let max_capacity = min_capacity.saturating_mul(MAX_REUSE_SIZE_FACTOR);
        let mut best_index = None;
        let mut best_capacity = usize::MAX;
        for (index, buffer) in self.buffers.iter().enumerate().rev() {
            let capacity = buffer.len();
            if capacity == min_capacity {
                best_index = Some(index);
                break;
            }
            if capacity > min_capacity && capacity <= max_capacity && capacity < best_capacity {
                best_index = Some(index);
                best_capacity = capacity;
            }
        }

        let buffer = self.buffers.remove(best_index?)?;
        self.idle_values -= buffer.len();
        Some(buffer)
    }

    fn retain(&mut self, values: Box<[f32]>) {
        let len = values.len();
        if len == 0 || len > MAX_IDLE_VALUES {
            return;
        }

        while self.buffers.len() >= MAX_IDLE_BUFFERS || self.idle_values > MAX_IDLE_VALUES - len {
            let Some(oldest) = self.buffers.pop_front() else {
                return;
            };
            self.idle_values -= oldest.len();
        }
        self.idle_values += len;
        self.buffers.push_back(values);
    }
}

pub struct DensityBuffer {
    values: Box<[f32]>,
    len: usize,
}

impl DensityBuffer {
    #[must_use]
    pub fn acquire(volume: &DensityVolume) -> Self {
        Self::with_len(volume.size())
    }

    #[must_use]
    pub fn with_len(len: usize) -> Self {
        let min_capacity = len.next_multiple_of(BUFFER_SIZE_INCREMENT);
        let values = (min_capacity <= MAX_IDLE_VALUES)
            .then(|| DENSITY_BUFFER_POOL.with(|pool| pool.borrow_mut().take_best(min_capacity)))
            .flatten()
            .unwrap_or_else(|| vec![0.0; min_capacity].into_boxed_slice());
        Self { values, len }
    }

    #[must_use]
    pub const fn capacity(&self) -> usize {
        self.values.len()
    }
}

impl Deref for DensityBuffer {
    type Target = [f32];

    #[inline]
    fn deref(&self) -> &[f32] {
        &self.values[..self.len]
    }
}

impl DerefMut for DensityBuffer {
    #[inline]
    fn deref_mut(&mut self) -> &mut [f32] {
        &mut self.values[..self.len]
    }
}

impl Drop for DensityBuffer {
    fn drop(&mut self) {
        let values = std::mem::take(&mut self.values);
        // Dropping during thread-local teardown must not resurrect the cache.
        let _ = DENSITY_BUFFER_POOL.try_with(|pool| pool.borrow_mut().retain(values));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn idle_chunk_buffers_obey_eight_mib_byte_cap() {
        const CHUNK_SAMPLES: usize = 16 * 384 * 16;
        const BUFFERS: usize = 24;
        let mut borrowed = Vec::with_capacity(BUFFERS);
        for _ in 0..BUFFERS {
            let mut buffer = DensityBuffer::with_len(CHUNK_SAMPLES);
            buffer[0] = 7.0;
            borrowed.push(buffer);
        }
        drop(borrowed);

        let after_churn: Vec<_> = (0..BUFFERS)
            .map(|_| DensityBuffer::with_len(CHUNK_SAMPLES))
            .collect();
        let reused = after_churn.iter().filter(|buffer| buffer[0] == 7.0).count();
        assert_eq!(reused, 21);
    }

    #[test]
    fn oversized_one_shot_allocation_does_not_evict_warm_buffer() {
        const OVERSIZED: usize = 8 * 1024 * 1024 / std::mem::size_of::<f32>() + 16;
        let mut small = DensityBuffer::with_len(101);
        small[0] = 7.0;
        drop(small);

        let mut large = DensityBuffer::with_len(OVERSIZED);
        large[0] = 23.0;
        drop(large);

        let warm = DensityBuffer::with_len(101);
        let fresh = DensityBuffer::with_len(OVERSIZED);
        assert_eq!(warm[0], 7.0);
        assert_eq!(fresh[0], 0.0);
        assert_eq!(fresh.len(), OVERSIZED);
    }

    #[test]
    fn tiny_buffers_keep_at_most_128_allocation_slots() {
        let mut borrowed = Vec::with_capacity(144);
        for _ in 0..144 {
            let mut buffer = DensityBuffer::with_len(16);
            buffer[0] = 7.0;
            borrowed.push(buffer);
        }
        drop(borrowed);

        let after_churn: Vec<_> = (0..144).map(|_| DensityBuffer::with_len(16)).collect();
        let reused = after_churn.iter().filter(|buffer| buffer[0] == 7.0).count();
        assert_eq!(reused, 128);
    }

    #[test]
    fn reuse_remains_smallest_sufficient_and_preserves_length() {
        let mut exact = DensityBuffer::with_len(17);
        let mut larger = DensityBuffer::with_len(40);
        let mut unrelated = DensityBuffer::with_len(80);
        exact[0] = 11.0;
        larger[0] = 22.0;
        unrelated[0] = 33.0;
        drop(exact);
        drop(larger);
        drop(unrelated);

        let exact = DensityBuffer::with_len(18);
        let reused = DensityBuffer::with_len(20);
        let fresh = DensityBuffer::with_len(22);
        assert_eq!((exact.len(), exact.capacity(), exact[0]), (18, 32, 11.0));
        assert_eq!((reused.len(), reused.capacity(), reused[0]), (20, 48, 22.0));
        assert_eq!((fresh.len(), fresh.capacity(), fresh[0]), (22, 32, 0.0));
    }
}
