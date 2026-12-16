use crate::memory_budget::MemoryWatermark;
use wasmtime::{ResourceLimiter, StoreLimits, StoreLimitsBuilder};

/// The Wasmtime per-store limiter plus the bootstrap memory watermark.
pub struct GuestMemoryLimiter {
    inner: StoreLimits,
    watermark: Option<MemoryWatermark>,
}

impl GuestMemoryLimiter {
    #[must_use]
    pub fn new(bootstrap_limit: Option<usize>) -> Self {
        Self {
            inner: Self::limits(bootstrap_limit),
            watermark: Some(MemoryWatermark::default()),
        }
    }

    fn limits(limit: Option<usize>) -> StoreLimits {
        let builder = StoreLimitsBuilder::new();
        match limit {
            Some(bytes) => builder.memory_size(bytes).build(),
            None => builder.build(),
        }
    }

    /// Installs the named cap without silently keeping any oversized bootstrap memory.
    ///
    /// # Errors
    /// Rejects activation if bootstrap admitted a memory growth above the named cap.
    pub fn activate(&mut self, limit: Option<usize>) -> wasmtime::Result<()> {
        if let (Some(limit), Some(watermark)) = (limit, &self.watermark)
            && !watermark.can_activate(limit)
        {
            return Err(wasmtime::Error::msg(format!(
                "plugin requested bootstrap memory ({}) above its configured limit ({limit})",
                watermark.peak_bytes(),
            )));
        }
        self.inner = Self::limits(limit);
        self.watermark = None;
        Ok(())
    }
}

impl ResourceLimiter for GuestMemoryLimiter {
    fn memory_growing(
        &mut self,
        current: usize,
        desired: usize,
        maximum: Option<usize>,
    ) -> wasmtime::Result<bool> {
        let allowed = self.inner.memory_growing(current, desired, maximum)?;
        if allowed && let Some(watermark) = &mut self.watermark {
            watermark.record_admitted(desired);
        }
        Ok(allowed)
    }

    fn memory_grow_failed(&mut self, error: wasmtime::Error) -> wasmtime::Result<()> {
        // Wasmtime can report a type-limit failure without a corresponding
        // memory_growing callback. Never erase an earlier admitted high-water mark.
        self.inner.memory_grow_failed(error)
    }

    fn table_growing(
        &mut self,
        current: usize,
        desired: usize,
        maximum: Option<usize>,
    ) -> wasmtime::Result<bool> {
        self.inner.table_growing(current, desired, maximum)
    }

    fn table_grow_failed(&mut self, error: wasmtime::Error) -> wasmtime::Result<()> {
        self.inner.table_grow_failed(error)
    }

    fn instances(&self) -> usize {
        self.inner.instances()
    }

    fn tables(&self) -> usize {
        self.inner.tables()
    }

    fn memories(&self) -> usize {
        self.inner.memories()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use wasmtime::{Engine, Memory, MemoryType, Store};

    #[test]
    fn actual_memory_creation_and_growth_match_selected_limits() -> wasmtime::Result<()> {
        const PAGE: usize = 65536;
        let engine = Engine::default();
        let mut store = Store::new(&engine, GuestMemoryLimiter::new(Some(2 * PAGE)));
        store.limiter(|budget| budget);
        assert!(Memory::new(&mut store, MemoryType::new(3, None)).is_err());
        let memory = Memory::new(&mut store, MemoryType::new(1, None))?;
        memory.grow(&mut store, 1)?;
        store
            .data_mut()
            .memory_grow_failed(wasmtime::Error::msg("test type-limit failure"))?;
        assert!(store.data_mut().activate(Some(PAGE)).is_err());
        store.data_mut().activate(Some(2 * PAGE))?;
        assert!(memory.grow(&mut store, 1).is_err());
        assert_eq!(memory.size(&store), 2);
        Ok(())
    }
}
