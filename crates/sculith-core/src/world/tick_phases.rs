use std::ffi::OsStr;
use std::fs::File;
use std::io::{self, BufWriter, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering::Relaxed};
use std::sync::{OnceLock, PoisonError, RwLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use crossbeam::queue::ArrayQueue;
use uuid::Uuid;

const DEFAULT_CAPACITY: usize = 8192;
const MAX_CAPACITY: usize = 131_072;
const READY_DIVISOR: usize = 32;
static PROFILE: OnceLock<Profile> = OnceLock::new();

pub(super) struct TrackerPhases {
    pub snapshot: Duration,
    pub visibility: Duration,
    pub packets: Duration,
    pub visibility_detail: Option<TrackerVisibilityPhases>,
}

pub(super) struct TrackerVisibilityPhases {
    pub moved_entities: Duration,
    pub moved_viewers: Duration,
    pub viewers: usize,
    pub moved_viewer_count: usize,
    pub reused_views: bool,
}

#[derive(Default)]
pub struct PlayerInputs {
    pub(super) bedrock: InputTiming,
    pub(super) java: InputTiming,
}

#[derive(Default)]
pub(super) struct InputTiming {
    total: Duration,
    longest: Duration,
    crossing_time: Duration,
    crossings: usize,
}

impl InputTiming {
    pub(super) fn record(&mut self, elapsed: Duration, changed_chunk: bool) {
        self.total += elapsed;
        self.longest = self.longest.max(elapsed);
        if changed_chunk {
            self.crossing_time += elapsed;
            self.crossings += 1;
        }
    }
}

pub(super) struct PlayerPhases {
    pub input: Duration,
    pub inputs: PlayerInputs,
    pub simulation: Duration,
    pub cache_clear: Duration,
    pub push: Duration,
    pub touch: Duration,
}

pub(super) struct PreludePhases {
    pub regional_navigation: Duration,
    pub block_updates: Duration,
    pub synced_block_events: Duration,
    pub active_chunks: Duration,
    pub poi_chunks: Duration,
    pub environment: Duration,
    pub raids: Duration,
}

pub(super) struct EntityPhases {
    pub start: Instant,
    pub selection: Duration,
    pub assignment: Duration,
    pub planning: Duration,
    pub execution: Duration,
    pub riders: Duration,
    pub spawn_order: Duration,
    pub tickable: usize,
    pub plan_attempted: bool,
    pub used_parallel: bool,
}

pub(super) struct WorldTick {
    pub movement_ns: u64,
    pub world: Uuid,
    pub tick: u64,
    pub start: Instant,
    pub end: Instant,
    pub prelude: Duration,
    pub prelude_phases: Option<PreludePhases>,
    pub tracker: TrackerPhases,
    pub player: Option<PlayerPhases>,
    pub entity: Option<EntityPhases>,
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

#[allow(
    clippy::large_enum_variant,
    reason = "The bounded buffer stores tick samples without allocating on the tick path."
)]
enum Record {
    World(WorldTick),
    Ready(ReadyChunks),
}

pub(super) struct Profile {
    anchor: Instant,
    anchor_unix_ns: u128,
    output: PathBuf,
    entity_output: Option<PathBuf>,
    tracker_output: Option<PathBuf>,
    player_output: Option<PathBuf>,
    prelude_output: Option<PathBuf>,
    // Producers share the read side. Only shutdown detaches the bounded queue.
    records: RwLock<Option<ArrayQueue<Record>>>,
    ready_batches: AtomicUsize,
    dropped: AtomicUsize,
}

fn record_capacity(value: Option<&str>) -> usize {
    value
        .and_then(|text| text.parse::<usize>().ok())
        .unwrap_or(DEFAULT_CAPACITY)
        .clamp(DEFAULT_CAPACITY, MAX_CAPACITY)
}

impl Profile {
    fn new(
        output: PathBuf,
        entity_output: Option<PathBuf>,
        tracker_output: Option<PathBuf>,
        player_output: Option<PathBuf>,
        prelude_output: Option<PathBuf>,
        capacity: usize,
    ) -> Self {
        let anchor = Instant::now();
        let anchor_unix_ns = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        Self {
            anchor,
            anchor_unix_ns,
            output,
            entity_output,
            tracker_output,
            player_output,
            prelude_output,
            records: RwLock::new(Some(ArrayQueue::new(capacity))),
            ready_batches: AtomicUsize::new(0),
            dropped: AtomicUsize::new(0),
        }
    }

    fn push(&self, record: Record) {
        // Chunk delivery and world ticks often finish together. Give each
        // producer its own queue slot without waiting for the file writer.
        if let Ok(pending) = self.records.try_read()
            && let Some(records) = pending.as_ref()
            && records.push(record).is_ok()
        {
            return;
        }
        self.dropped.fetch_add(1, Relaxed);
    }

    pub(super) fn record_world(&self, sample: WorldTick) {
        self.push(Record::World(sample));
    }

    pub(super) const fn records_entity_phases(&self) -> bool {
        self.entity_output.is_some()
    }

    pub(super) const fn records_tracker_phases(&self) -> bool {
        self.tracker_output.is_some()
    }

    pub(super) const fn records_player_phases(&self) -> bool {
        self.player_output.is_some()
    }

    pub(super) const fn records_prelude_phases(&self) -> bool {
        self.prelude_output.is_some()
    }

    pub(super) fn record_ready(&self, sample: ReadyChunks) {
        self.push(Record::Ready(sample));
    }

    fn write(&self) -> io::Result<()> {
        let records = self
            .records
            .write()
            .unwrap_or_else(PoisonError::into_inner)
            .take();
        let Some(records) = records else {
            return Ok(());
        };
        let records: Vec<_> = records.into_iter().collect();
        let dropped = self.dropped.load(Relaxed);
        let mut output = BufWriter::new(File::create(&self.output)?);
        writeln!(
            output,
            "meta\t1\t{}\t{}\t{READY_DIVISOR}",
            self.anchor_unix_ns, dropped
        )?;
        let elapsed = |time: Instant| time.saturating_duration_since(self.anchor).as_nanos();
        for sample in &records {
            match sample {
                Record::World(row) => {
                    // Intervening input work belongs to this tick's budget. Keep
                    // its duration separate from the actual start/end timestamps.
                    if row.movement_ns != 0 {
                        writeln!(
                            output,
                            "movement\t{}\t{}\t{}",
                            row.world, row.tick, row.movement_ns
                        )?;
                    }
                    writeln!(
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
                    )?;
                }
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
        output.flush()?;
        if let Some(path) = self.entity_output.as_deref()
            && let Err(error) = self.write_entity_phases(path, &records, dropped)
        {
            tracing::warn!(%error, path = %path.display(), "Could not write entity tick phases");
        }
        if let Some(path) = self.tracker_output.as_deref()
            && let Err(error) = self.write_tracker_phases(path, &records, dropped)
        {
            tracing::warn!(%error, path = %path.display(), "Could not write tracker visibility phases");
        }
        if let Some(path) = self.player_output.as_deref()
            && let Err(error) = self.write_player_phases(path, &records, dropped)
        {
            tracing::warn!(%error, path = %path.display(), "Could not write player tick phases");
        }
        if let Some(path) = self.prelude_output.as_deref()
            && let Err(error) = self.write_prelude_phases(path, &records, dropped)
        {
            tracing::warn!(%error, path = %path.display(), "Could not write world preparation phases");
        }
        Ok(())
    }

    fn open_detail(&self, path: &Path, dropped: usize) -> io::Result<BufWriter<File>> {
        // A sidecar must not overwrite earlier captures or another profile.
        let mut output = BufWriter::new(File::options().write(true).create_new(true).open(path)?);
        writeln!(output, "meta\t1\t{}\t{}", self.anchor_unix_ns, dropped)?;
        Ok(output)
    }

    fn write_entity_phases(
        &self,
        path: &Path,
        records: &[Record],
        dropped: usize,
    ) -> io::Result<()> {
        let mut output = self.open_detail(path, dropped)?;
        for sample in records {
            if let Record::World(row) = sample
                && let Some(entity) = &row.entity
            {
                writeln!(
                    output,
                    "entity\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}",
                    row.world,
                    row.tick,
                    entity
                        .start
                        .saturating_duration_since(self.anchor)
                        .as_nanos(),
                    entity.selection.as_nanos(),
                    entity.assignment.as_nanos(),
                    entity.planning.as_nanos(),
                    entity.execution.as_nanos(),
                    entity.riders.as_nanos(),
                    entity.spawn_order.as_nanos(),
                    entity.tickable,
                    u8::from(entity.plan_attempted),
                    u8::from(entity.used_parallel),
                )?;
            }
        }
        output.flush()
    }

    fn write_tracker_phases(
        &self,
        path: &Path,
        records: &[Record],
        dropped: usize,
    ) -> io::Result<()> {
        let mut output = self.open_detail(path, dropped)?;
        for sample in records {
            if let Record::World(row) = sample
                && let Some(visibility) = &row.tracker.visibility_detail
            {
                writeln!(
                    output,
                    "tracker\t{}\t{}\t{}\t{}\t{}\t{}\t{}",
                    row.world,
                    row.tick,
                    visibility.moved_entities.as_nanos(),
                    visibility.moved_viewers.as_nanos(),
                    visibility.viewers,
                    visibility.moved_viewer_count,
                    u8::from(visibility.reused_views),
                )?;
            }
        }
        output.flush()
    }

    fn write_player_phases(
        &self,
        path: &Path,
        records: &[Record],
        dropped: usize,
    ) -> io::Result<()> {
        let mut output = self.open_detail(path, dropped)?;
        for sample in records {
            if let Record::World(row) = sample
                && let Some(player) = &row.player
            {
                write!(
                    output,
                    "player\t{}\t{}\t{}\t{}\t{}\t{}\t{}",
                    row.world,
                    row.tick,
                    player.input.as_nanos(),
                    player.simulation.as_nanos(),
                    player.cache_clear.as_nanos(),
                    player.push.as_nanos(),
                    player.touch.as_nanos(),
                )?;
                for input in [&player.inputs.bedrock, &player.inputs.java] {
                    write!(
                        output,
                        "\t{}\t{}\t{}\t{}",
                        input.total.as_nanos(),
                        input.longest.as_nanos(),
                        input.crossing_time.as_nanos(),
                        input.crossings,
                    )?;
                }
                writeln!(output)?;
            }
        }
        output.flush()
    }

    fn write_prelude_phases(
        &self,
        path: &Path,
        records: &[Record],
        dropped: usize,
    ) -> io::Result<()> {
        let mut output = self.open_detail(path, dropped)?;
        for sample in records {
            if let Record::World(row) = sample
                && let Some(prelude) = &row.prelude_phases
            {
                writeln!(
                    output,
                    "prelude\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}",
                    row.world,
                    row.tick,
                    prelude.regional_navigation.as_nanos(),
                    prelude.block_updates.as_nanos(),
                    prelude.synced_block_events.as_nanos(),
                    prelude.active_chunks.as_nanos(),
                    prelude.poi_chunks.as_nanos(),
                    prelude.environment.as_nanos(),
                    prelude.raids.as_nanos(),
                )?;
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
            let entity_output =
                std::env::var_os("SCULITH_BENCH_ENTITY_PHASES_OUTPUT").map(PathBuf::from);
            let tracker_output =
                std::env::var_os("SCULITH_BENCH_TRACKER_PHASES_OUTPUT").map(PathBuf::from);
            let player_output =
                std::env::var_os("SCULITH_BENCH_PLAYER_PHASES_OUTPUT").map(PathBuf::from);
            let prelude_output =
                std::env::var_os("SCULITH_BENCH_PRELUDE_PHASES_OUTPUT").map(PathBuf::from);
            Profile::new(
                output,
                entity_output,
                tracker_output,
                player_output,
                prelude_output,
                record_capacity(std::env::var("SCULITH_BENCH_TICK_CAPACITY").ok().as_deref()),
            )
        });
    }
}

pub(super) fn profile() -> Option<&'static Profile> {
    PROFILE.get()
}

// A synchronous /kill can release thousands of actors. Sum its work locally
// instead of writing one trace per actor. No timer runs on a scored server.
#[derive(Clone, Copy, Default)]
pub struct RemovalPhases {
    pub actors: usize,
    pub lookup: Duration,
    pub claim: Duration,
    pub links: Duration,
    pub tracker: Duration,
    pub registry: Duration,
    pub java: Duration,
    pub bedrock: Duration,
}

thread_local! {
    static REMOVALS: std::cell::Cell<Option<RemovalPhases>> = const { std::cell::Cell::new(None) };
}

impl RemovalPhases {
    pub fn measure(run: impl FnOnce()) -> Self {
        // A callback may run another command or unwind.
        struct Restore(Option<RemovalPhases>);
        impl Drop for Restore {
            fn drop(&mut self) {
                REMOVALS.set(self.0);
            }
        }
        let _restore = Restore(REMOVALS.replace(Some(Self::default())));
        run();
        REMOVALS.take().unwrap_or_default()
    }

    pub(super) fn start() -> Option<Instant> {
        profile()?;
        REMOVALS.get().is_some().then(Instant::now)
    }

    /// Keep adjacent intervals disjoint. No clock read when the probe is off.
    pub(super) fn lap(previous: &mut Option<Instant>) -> Duration {
        let Some(previous) = previous else {
            return Duration::ZERO;
        };
        let now = Instant::now();
        now.duration_since(std::mem::replace(previous, now))
    }

    pub(super) fn record(
        start: Option<Instant>,
        split: Option<Instant>,
        accumulate: impl FnOnce(&mut Self, Duration, Duration),
    ) {
        if let Some((start, split)) = start.zip(split) {
            let second = split.elapsed();
            if let Some(mut totals) = REMOVALS.take() {
                accumulate(&mut totals, split.duration_since(start), second);
                REMOVALS.set(Some(totals));
            }
        }
    }
}

/// High-volume diagnostics only. A scored run records the outer command
/// time but does not enable the entity phase profile.
pub fn trace_entity_work() -> bool {
    profile().is_some_and(Profile::records_entity_phases)
        && tracing::enabled!(target: "sculith::benchmark", tracing::Level::TRACE)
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
    use std::fmt::Write as _;

    use super::*;

    #[test]
    fn removal_laps_advance_one_shared_boundary() {
        let mut off = None;
        assert_eq!(RemovalPhases::lap(&mut off), Duration::ZERO);
        assert_eq!(off, None);
        let first = Instant::now();
        let mut clock = Some(first);
        let lookup = RemovalPhases::lap(&mut clock);
        assert_eq!(clock, Some(first + lookup));
        let claim = RemovalPhases::lap(&mut clock);
        assert_eq!(clock, Some(first + lookup + claim));
    }

    #[test]
    fn nested_removal_traces_keep_distinct_totals() {
        let record = |actors| {
            let start = Instant::now();
            let split = start + Duration::from_nanos(120);
            RemovalPhases::record(Some(start), Some(split), |data, tracker, _| {
                data.actors += actors;
                data.tracker += tracker;
            });
        };
        assert!(REMOVALS.get().is_none());
        let outer = RemovalPhases::measure(|| {
            record(2);
            let inner = RemovalPhases::measure(|| record(13));
            assert_eq!(inner.actors, 13);
            assert_eq!(inner.tracker, Duration::from_nanos(120));
            record(5);
        });
        assert_eq!(outer.actors, 7);
        assert_eq!(outer.tracker, Duration::from_nanos(240));
        assert!(REMOVALS.get().is_none());
    }

    fn measured_world_tick(
        start: Instant,
        tick: u64,
        plan_attempted: bool,
        used_parallel: bool,
    ) -> WorldTick {
        let ns = Duration::from_nanos;
        let moved_viewer_count = usize::from(plan_attempted) + usize::from(used_parallel);
        WorldTick {
            movement_ns: 0,
            world: Uuid::nil(),
            tick,
            start,
            end: start + ns(50),
            prelude: ns(28),
            prelude_phases: Some(PreludePhases {
                regional_navigation: ns(1),
                block_updates: ns(2),
                synced_block_events: ns(3),
                active_chunks: ns(4),
                poi_chunks: ns(5),
                environment: ns(6),
                raids: ns(7),
            }),
            tracker: TrackerPhases {
                snapshot: ns(3),
                visibility: ns(4),
                packets: ns(5),
                visibility_detail: Some(TrackerVisibilityPhases {
                    moved_entities: ns(1),
                    moved_viewers: ns(3),
                    viewers: 2,
                    moved_viewer_count,
                    reused_views: moved_viewer_count == 2,
                }),
            },
            player: Some(PlayerPhases {
                input: ns(5),
                inputs: {
                    let mut inputs = PlayerInputs::default();
                    inputs.bedrock.record(ns(1), false);
                    inputs.bedrock.record(ns(2), true);
                    inputs.java.record(ns(2), false);
                    inputs
                },
                simulation: ns(4),
                cache_clear: ns(3),
                push: ns(2),
                touch: ns(1),
            }),
            entity: Some(EntityPhases {
                start: start + ns(10),
                selection: ns(1),
                assignment: ns(2),
                planning: ns(3),
                execution: ns(4),
                riders: ns(5),
                spawn_order: ns(6),
                tickable: 10,
                plan_attempted,
                used_parallel,
            }),
            players: 2,
            entities: 12,
            coordinated: false,
        }
    }

    #[test]
    fn long_captures_have_a_bounded_memory_budget() {
        assert_eq!(record_capacity(None), DEFAULT_CAPACITY);
        assert_eq!(record_capacity(Some("invalid")), DEFAULT_CAPACITY);
        assert_eq!(record_capacity(Some("0")), DEFAULT_CAPACITY);
        assert_eq!(record_capacity(Some("65536")), 65_536);
        assert_eq!(record_capacity(Some("5000000")), MAX_CAPACITY);
    }

    #[test]
    fn details_keep_the_world_format_and_report_execution_modes()
    -> Result<(), Box<dyn std::error::Error>> {
        let folder = tempfile::tempdir()?;
        let world_path = folder.path().join("tick-phases.tsv");
        let entity_path = folder.path().join("entity-phases.tsv");
        let tracker_path = folder.path().join("tracker-phases.tsv");
        let player_path = folder.path().join("player-phases.tsv");
        let prelude_path = folder.path().join("prelude-phases.tsv");
        let profile = Profile::new(
            world_path.clone(),
            Some(entity_path.clone()),
            Some(tracker_path.clone()),
            Some(player_path.clone()),
            Some(prelude_path.clone()),
            DEFAULT_CAPACITY,
        );
        let world = Uuid::nil();
        let ns = Duration::from_nanos;
        let mut expected_world = format!("meta\t1\t{}\t0\t32\n", profile.anchor_unix_ns);
        let mut expected_entity = format!("meta\t1\t{}\t0\n", profile.anchor_unix_ns);
        let mut expected_tracker = expected_entity.clone();
        let mut expected_player = expected_entity.clone();
        let mut expected_prelude = expected_entity.clone();
        for (tick, plan_attempted, used_parallel) in
            [(1, false, false), (2, true, false), (3, true, true)]
        {
            let start = profile.anchor + ns(tick * 100);
            let moved_viewer_count = usize::from(plan_attempted) + usize::from(used_parallel);
            profile.record_world(measured_world_tick(
                start,
                tick,
                plan_attempted,
                used_parallel,
            ));
            writeln!(
                expected_world,
                "world\t{world}\t{tick}\t{}\t{}\t28\t3\t4\t5\t2\t12\t0",
                tick * 100,
                tick * 100 + 50
            )?;
            writeln!(
                expected_entity,
                "entity\t{world}\t{tick}\t{}\t1\t2\t3\t4\t5\t6\t10\t{}\t{}",
                tick * 100 + 10,
                u8::from(plan_attempted),
                u8::from(used_parallel)
            )?;
            writeln!(
                expected_tracker,
                "tracker\t{world}\t{tick}\t1\t3\t2\t{moved_viewer_count}\t{}",
                u8::from(moved_viewer_count == 2)
            )?;
            writeln!(
                expected_player,
                "player\t{world}\t{tick}\t5\t4\t3\t2\t1\t3\t2\t2\t1\t2\t2\t0\t0"
            )?;
            writeln!(
                expected_prelude,
                "prelude\t{world}\t{tick}\t1\t2\t3\t4\t5\t6\t7"
            )?;
        }
        profile.write()?;
        assert_eq!(std::fs::read_to_string(world_path)?, expected_world);
        assert_eq!(std::fs::read_to_string(entity_path)?, expected_entity);
        assert_eq!(std::fs::read_to_string(tracker_path)?, expected_tracker);
        assert_eq!(std::fs::read_to_string(player_path)?, expected_player);
        assert_eq!(std::fs::read_to_string(prelude_path)?, expected_prelude);
        Ok(())
    }

    fn ready(start: Instant, tick: u64) -> ReadyChunks {
        ReadyChunks {
            world: Uuid::nil(),
            tick,
            start,
            end: start,
            snapshot: Duration::ZERO,
            chunks: 0,
            scanned: 0,
            matched: 0,
        }
    }

    #[test]
    fn concurrent_tick_samples_keep_their_order() -> Result<(), Box<dyn std::error::Error>> {
        let folder = tempfile::tempdir()?;
        let path = folder.path().join("concurrent.tsv");
        let profile = Profile::new(path.clone(), None, None, None, None, DEFAULT_CAPACITY);
        // Simulate a worker retaining its read guard while the other workers publish.
        let pending = profile.records.read().map_err(|_| "capture poisoned")?;
        std::thread::scope(|scope| {
            let profile = &profile;
            for lane in 0..8 {
                scope.spawn(move || {
                    for tick in (lane..1024).step_by(8) {
                        let start = profile.anchor + Duration::from_millis(tick);
                        if lane == 0 {
                            profile.record_world(measured_world_tick(start, tick, false, false));
                        } else {
                            profile.record_ready(ready(start, tick));
                        }
                    }
                });
            }
        });
        drop(pending);
        profile.write()?;
        profile.write()?;
        let text = std::fs::read_to_string(path)?;
        let mut lines = text.lines();
        let header = lines.next().ok_or("missing header")?;
        assert_eq!(
            header,
            format!("meta\t1\t{}\t0\t32", profile.anchor_unix_ns)
        );
        let mut seen = [false; 1024];
        let mut world_ticks = Vec::new();
        for line in lines {
            let mut fields = line.split('\t');
            let kind = fields.next().ok_or("missing record kind")?;
            let tick = fields.nth(1).ok_or("missing tick")?.parse::<usize>()?;
            assert!(!seen[tick]);
            seen[tick] = true;
            if tick.is_multiple_of(8) {
                assert_eq!(kind, "world");
                world_ticks.push(tick);
            } else {
                assert_eq!(kind, "ready");
            }
        }
        assert!(seen.into_iter().all(|present| present));
        assert!(world_ticks.into_iter().eq((0..1024).step_by(8)));
        Ok(())
    }

    #[test]
    fn full_and_closed_buffers_count_drops() -> Result<(), Box<dyn std::error::Error>> {
        let folder = tempfile::tempdir()?;
        let path = folder.path().join("full.tsv");
        let capacity = record_capacity(Some("16384"));
        let profile = Profile::new(path.clone(), None, None, None, None, capacity);
        for _ in 0..capacity {
            profile.record_ready(ready(profile.anchor, 0));
        }
        assert_eq!(profile.dropped.load(Relaxed), 0);
        profile.record_ready(ready(profile.anchor, 1));
        profile.write()?;
        let text = std::fs::read_to_string(path)?;
        let mut lines = text.lines();
        let header = lines.next().ok_or("missing header")?;
        assert_eq!(
            header,
            format!("meta\t1\t{}\t1\t32", profile.anchor_unix_ns)
        );
        assert_eq!(lines.count(), 16_384);
        profile.record_ready(ready(profile.anchor, 2));
        assert_eq!(profile.dropped.load(Relaxed), 2);
        Ok(())
    }
}
