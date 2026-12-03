use std::ffi::OsStr;
use std::fs::File;
use std::io::{self, BufWriter, Write};
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering::Relaxed};
use std::sync::{Mutex, OnceLock, PoisonError};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use uuid::Uuid;

const CAPACITY: usize = 8192;
const READY_DIVISOR: usize = 32;
static PROFILE: OnceLock<Profile> = OnceLock::new();

pub(super) struct TrackerPhases {
    pub snapshot: Duration,
    pub visibility: Duration,
    pub packets: Duration,
}

pub(super) struct WorldTick {
    pub world: Uuid,
    pub tick: u64,
    pub start: Instant,
    pub end: Instant,
    pub prelude: Duration,
    pub tracker: TrackerPhases,
    pub players: usize,
    pub entities: usize,
    pub coordinated: bool,
}

pub(super) struct ReadyChunks {
    pub world: Uuid,
    pub tick: u64,
    pub start: Instant,
    pub end: Instant,
    pub snapshot: Duration,
    pub chunks: usize,
    pub scanned: usize,
    pub matched: usize,
}

enum Record {
    World(WorldTick),
    Ready(ReadyChunks),
}

pub(super) struct Profile {
    anchor: Instant,
    anchor_unix_ns: u128,
    output: PathBuf,
    records: Mutex<Option<Vec<Record>>>,
    ready_batches: AtomicUsize,
    dropped: AtomicUsize,
}

impl Profile {
    fn new(output: PathBuf) -> Self {
        let anchor = Instant::now();
        let anchor_unix_ns = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        Self {
            anchor,
            anchor_unix_ns,
            output,
            records: Mutex::new(Some(Vec::with_capacity(CAPACITY))),
            ready_batches: AtomicUsize::new(0),
            dropped: AtomicUsize::new(0),
        }
    }

    fn push(&self, record: Record) {
        // Tick and chunk delivery workers never wait for diagnostics or allocate here.
        if let Ok(mut pending) = self.records.try_lock()
            && let Some(records) = pending.as_mut()
            && records.len() < CAPACITY
        {
            records.push(record);
        } else {
            self.dropped.fetch_add(1, Relaxed);
        }
    }

    pub(super) fn record_world(&self, sample: WorldTick) {
        self.push(Record::World(sample));
    }

    pub(super) fn record_ready(&self, sample: ReadyChunks) {
        self.push(Record::Ready(sample));
    }

    fn write(&self) -> io::Result<()> {
        let records = self
            .records
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take();
        let Some(records) = records else {
            return Ok(());
        };
        let mut output = BufWriter::new(File::create(&self.output)?);
        writeln!(
            output,
            "meta\t1\t{}\t{}\t{READY_DIVISOR}",
            self.anchor_unix_ns,
            self.dropped.load(Relaxed)
        )?;
        let elapsed = |time: Instant| time.saturating_duration_since(self.anchor).as_nanos();
        for sample in records {
            match sample {
                Record::World(row) => writeln!(
                    output,
                    "world\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}",
                    row.world,
                    row.tick,
                    elapsed(row.start),
                    elapsed(row.end),
                    row.prelude.as_nanos(),
                    row.tracker.snapshot.as_nanos(),
                    row.tracker.visibility.as_nanos(),
                    row.tracker.packets.as_nanos(),
                    row.players,
                    row.entities,
                    u8::from(row.coordinated),
                )?,
                Record::Ready(row) => writeln!(
                    output,
                    "ready\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}",
                    row.world,
                    row.tick,
                    elapsed(row.start),
                    elapsed(row.end),
                    row.snapshot.as_nanos(),
                    row.chunks,
                    row.scanned,
                    row.matched,
                )?,
            }
        }
        output.flush()
    }
}

pub fn enable_from_env() {
    if std::env::var_os("SCULITH_BENCH_TICK_PHASES").as_deref() == Some(OsStr::new("1")) {
        PROFILE.get_or_init(|| {
            let output = std::env::var_os("SCULITH_BENCH_TICK_PHASES_OUTPUT")
                .map_or_else(|| PathBuf::from("tick-phases.tsv"), PathBuf::from);
            Profile::new(output)
        });
    }
}

pub(super) fn profile() -> Option<&'static Profile> {
    PROFILE.get()
}

pub(super) fn sample_ready() -> Option<&'static Profile> {
    profile().filter(|profile| {
        profile
            .ready_batches
            .fetch_add(1, Relaxed)
            .is_multiple_of(READY_DIVISOR)
    })
}

pub async fn flush() {
    if let Some(profile) = PROFILE.get() {
        match tokio::task::spawn_blocking(move || profile.write()).await {
            Ok(Ok(())) => {}
            Ok(Err(error)) => {
                tracing::warn!(%error, path = %profile.output.display(), "Could not write tick phases");
            }
            Err(error) => tracing::warn!(%error, "Tick phase writer did not complete"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn busy_and_full_buffers_drop_samples() -> Result<(), &'static str> {
        let profile = Profile::new(PathBuf::new());
        let row = || ReadyChunks {
            world: Uuid::nil(),
            tick: 0,
            start: profile.anchor,
            end: profile.anchor,
            snapshot: Duration::ZERO,
            chunks: 0,
            scanned: 0,
            matched: 0,
        };
        let mut locked = profile
            .records
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        profile.record_ready(row());
        let records = locked.as_mut().ok_or("capture is already closed")?;
        assert!(records.is_empty());
        records.resize_with(CAPACITY, || Record::Ready(row()));
        drop(locked);

        profile.record_ready(row());
        let locked = profile
            .records
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let records = locked.as_ref().ok_or("capture is already closed")?;
        assert_eq!(records.len(), CAPACITY);
        assert_eq!(profile.dropped.load(Relaxed), 2);
        Ok(())
    }
}
