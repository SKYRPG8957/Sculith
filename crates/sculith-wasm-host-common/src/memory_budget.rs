use std::collections::HashMap;

const MIB: u64 = 1024 * 1024;
const OVERRIDE_ONLY_BOOTSTRAP_FLOOR_MIB: u64 = 512;

/// Compiles operator memory settings into a pre-metadata envelope and exact, named limits.
#[derive(Default)]
pub struct MemoryPolicy {
    global_mb: Option<u64>,
    overrides_mb: HashMap<String, u64>,
}

impl MemoryPolicy {
    #[must_use]
    pub fn new(
        global_mb: Option<u64>,
        overrides_mb: impl IntoIterator<Item = (String, u64)>,
    ) -> Self {
        Self {
            global_mb,
            overrides_mb: overrides_mb.into_iter().collect(),
        }
    }

    /// The guest reports its name only after it has instantiated. Budget for the
    /// largest explicit override until then; when only overrides are configured,
    /// preserve headroom for unnamed plugins without leaving bootstrap uncapped.
    #[must_use]
    pub fn startup_bytes(&self) -> Option<usize> {
        self.overrides_mb
            .values()
            .copied()
            .max()
            .map_or(self.global_mb, |maximum| {
                Some(maximum.max(self.global_mb.unwrap_or(OVERRIDE_ONLY_BOOTSTRAP_FLOOR_MIB)))
            })
            .map(megabytes_to_bytes)
    }

    /// The exact post-bootstrap cap; no configuration means no runtime cap.
    #[must_use]
    pub fn exact_bytes(&self, name: &str) -> Option<usize> {
        self.overrides_mb
            .get(name)
            .copied()
            .or(self.global_mb)
            .map(megabytes_to_bytes)
    }
}

/// Converts configured MiB to bytes without overflow on 32-bit hosts.
#[must_use]
pub fn megabytes_to_bytes(mb: u64) -> usize {
    usize::try_from(mb.saturating_mul(MIB)).unwrap_or(usize::MAX)
}

/// High-water mark of an individual non-shared memory observed during bootstrap.
#[derive(Default)]
pub struct MemoryWatermark {
    peak: usize,
}

impl MemoryWatermark {
    /// Records a growth that the limiter admitted, before Wasmtime allocates it.
    pub const fn record_admitted(&mut self, desired: usize) {
        if desired > self.peak {
            self.peak = desired;
        }
    }

    /// A stricter limit cannot shrink a memory already created at bootstrap.
    #[must_use]
    pub const fn can_activate(&self, limit: usize) -> bool {
        self.peak <= limit
    }

    #[must_use]
    pub const fn peak_bytes(&self) -> usize {
        self.peak
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const MIB: usize = 1024 * 1024;

    #[test]
    fn unnamed_bootstrap_ceiling_allows_larger_explicit_overrides_and_retains_exact_limits() {
        let policy = MemoryPolicy::new(Some(64), [("larger".into(), 128), ("smaller".into(), 32)]);
        assert_eq!(policy.startup_bytes(), Some(128 * MIB));
        assert_eq!(policy.exact_bytes("larger"), Some(128 * MIB));
        assert_eq!(policy.exact_bytes("smaller"), Some(32 * MIB));
        assert_eq!(policy.exact_bytes("other"), Some(64 * MIB));
    }

    #[test]
    fn only_override_policy_bounds_bootstrap_but_does_not_limit_unconfigured_runtime() {
        let policy = MemoryPolicy::new(None, [("limited".into(), 128)]);
        assert_eq!(policy.startup_bytes(), Some(512 * MIB));
        assert_eq!(policy.exact_bytes("limited"), Some(128 * MIB));
        assert_eq!(policy.exact_bytes("other"), None);
        assert_eq!(MemoryPolicy::default().startup_bytes(), None);
        let large = MemoryPolicy::new(None, [("large".into(), 768)]);
        assert_eq!(large.startup_bytes(), Some(768 * MIB));
    }

    #[test]
    fn exact_activation_checks_monotonic_admitted_bootstrap_growth() {
        let mut watermark = MemoryWatermark::default();
        watermark.record_admitted(16 * MIB);
        assert!(watermark.can_activate(32 * MIB));
        watermark.record_admitted(64 * MIB);
        watermark.record_admitted(24 * MIB);
        assert!(!watermark.can_activate(32 * MIB));
        assert!(watermark.can_activate(64 * MIB));
    }

    #[test]
    fn oversized_mib_cap_saturates_without_wrapping() {
        let max = MemoryPolicy::new(Some(u64::MAX), []);
        assert_eq!(max.startup_bytes(), Some(usize::MAX));
        assert_eq!(max.exact_bytes("unknown"), Some(usize::MAX));
    }
}
