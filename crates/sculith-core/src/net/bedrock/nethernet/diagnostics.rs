//! A shareable, bounded connection log. Never record offers, candidate strings,
//! channel labels, addresses, identities, payloads or free-form error messages.
use std::{
    fmt, io,
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
    time::Instant,
};

use tokio::{fs, io::AsyncWriteExt, sync::mpsc};
use tracing::{info, warn};

const FILE_LIMIT: usize = 4 * 1024 * 1024;
const QUEUE_LIMIT: usize = 512;
const HEADER: &str = concat!(
    "Sculith ",
    env!("CARGO_PKG_VERSION"),
    " NetherNet diagnostics v1\n"
);

struct Journal {
    queue: mpsc::Sender<String>,
    next: AtomicU64,
    dropped: Arc<AtomicU64>,
    started: Instant,
}

#[derive(Clone, Default)]
pub(super) struct Diagnostics(Option<Arc<Journal>>);

#[derive(Clone, Default)]
pub(super) struct ConnectionLog {
    journal: Option<Arc<Journal>>,
    id: u64,
}

impl Diagnostics {
    pub(super) async fn start(enabled: bool) -> Self {
        if !enabled {
            return Self::default();
        }
        match Self::open(Path::new("logs/nethernet.log"), FILE_LIMIT).await {
            Ok(log) => {
                info!("NetherNet diagnostics enabled in logs/nethernet.log");
                log
            }
            Err(error) => {
                warn!(%error, "Could not open logs/nethernet.log. Continuing without NetherNet diagnostics");
                Self::default()
            }
        }
    }

    async fn open(path: &Path, limit: usize) -> io::Result<Self> {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).await?;
        }
        let writer = Writer::open(path.to_owned(), limit).await?;
        let (queue, rx) = mpsc::channel(QUEUE_LIMIT);
        let dropped = Arc::new(AtomicU64::new(0));
        let losses = dropped.clone();
        tokio::spawn(async move {
            if let Err(error) = writer.run(rx, &losses).await {
                warn!(%error, "Stopped writing NetherNet diagnostics");
            }
        });
        Ok(Self(Some(Arc::new(Journal {
            queue,
            dropped,
            next: AtomicU64::new(1),
            started: Instant::now(),
        }))))
    }

    pub(super) fn connection(&self) -> ConnectionLog {
        ConnectionLog {
            journal: self.0.clone(),
            id: self
                .0
                .as_ref()
                .map_or(0, |log| log.next.fetch_add(1, Ordering::Relaxed)),
        }
    }
}

impl ConnectionLog {
    pub(super) fn idle_timeout(
        &self,
        idle_ms: u128,
        queued_bytes: usize,
        columns: Option<(usize, usize)>,
    ) {
        if let Some((ready, sent)) = columns {
            let pending = sent.saturating_sub(ready);
            self.record(format_args!(
                "timeout reason=idle idle_ms={idle_ms} queued_bytes={queued_bytes} ready_columns={ready} pending_columns={pending}"
            ));
        } else {
            self.record(format_args!(
                "timeout reason=idle idle_ms={idle_ms} queued_bytes={queued_bytes} terrain=unavailable"
            ));
        }
    }

    /// Only fixed event names, enums and numeric transport metadata belong here.
    /// Dropping a record is preferable to blocking a WebRTC callback on disk I/O.
    pub(super) fn record(&self, event: fmt::Arguments<'_>) {
        let Some(journal) = &self.journal else { return };
        match journal.queue.try_reserve() {
            Ok(permit) => permit.send(format!(
                "ms={} session={} {event}\n",
                journal.started.elapsed().as_millis(),
                self.id,
            )),
            Err(mpsc::error::TrySendError::Full(())) => {
                journal.dropped.fetch_add(1, Ordering::Relaxed);
            }
            Err(mpsc::error::TrySendError::Closed(())) => {}
        }
    }
}

struct Writer {
    file: fs::File,
    path: PathBuf,
    size: usize,
    limit: usize,
}

impl Writer {
    async fn open(path: PathBuf, limit: usize) -> io::Result<Self> {
        // Close the old handle before rotating on Windows. Never append to a
        // previous run whose session numbers may overlap the current one.
        if fs::try_exists(&path).await? {
            fs::rename(&path, path.with_extension("previous.log")).await?;
        }
        let mut file = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&path)
            .await?;
        file.write_all(HEADER.as_bytes()).await?;
        file.flush().await?;
        Ok(Self {
            file,
            path,
            size: HEADER.len(),
            limit,
        })
    }

    async fn run(mut self, mut rx: mpsc::Receiver<String>, dropped: &AtomicU64) -> io::Result<()> {
        while let Some(line) = rx.recv().await {
            let missed = dropped.swap(0, Ordering::Relaxed);
            let line = if missed == 0 {
                line
            } else {
                format!("dropped={missed}\n{line}")
            };
            if self.size + line.len() > self.limit {
                let Self {
                    file, path, limit, ..
                } = self;
                drop(file);
                self = Self::open(path, limit).await?;
            }
            self.file.write_all(line.as_bytes()).await?;
            self.file.flush().await?;
            self.size += line.len();
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn a_full_log_queue_never_blocks_channel_setup() -> io::Result<()> {
        let (queue, mut rx) = mpsc::channel(1);
        let count = Arc::new(AtomicU64::new(0));
        let log = Diagnostics(Some(Arc::new(Journal {
            queue,
            dropped: count.clone(),
            next: AtomicU64::new(1),
            started: Instant::now(),
        })));
        let one = log.connection();
        let two = log.connection();
        one.record(format_args!("offer"));
        two.record(format_args!("skipped"));
        assert_eq!(count.load(Ordering::Relaxed), 1);
        assert!(
            rx.try_recv()
                .map_err(io::Error::other)?
                .ends_with(" session=1 offer\n")
        );
        two.record(format_args!("accepted"));
        assert!(
            rx.try_recv()
                .map_err(io::Error::other)?
                .ends_with(" session=2 accepted\n")
        );
        two.idle_timeout(30_012, 4_321, Some((2, 5)));
        assert!(rx.try_recv().map_err(io::Error::other)?.ends_with(
            " session=2 timeout reason=idle idle_ms=30012 queued_bytes=4321 ready_columns=2 pending_columns=3\n"
        ));
        one.idle_timeout(10_050, 0, None);
        assert!(rx.try_recv().map_err(io::Error::other)?.ends_with(
            " session=1 timeout reason=idle idle_ms=10050 queued_bytes=0 terrain=unavailable\n"
        ));
        Ok(())
    }

    #[tokio::test]
    async fn restart_and_rotation_keep_one_previous_log() -> io::Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("nethernet.log");
        let backup = path.with_extension("previous.log");
        fs::write(&path, b"older run").await?;
        let sample = "session=2 accepted\n";
        let writer = Writer::open(path.clone(), HEADER.len() + sample.len()).await?;
        assert_eq!(fs::read(&backup).await?, b"older run");
        let (tx, rx) = mpsc::channel(2);
        tx.try_send("session=1 closed\n".into())
            .map_err(io::Error::other)?;
        tx.try_send(sample.into()).map_err(io::Error::other)?;
        drop(tx);
        writer.run(rx, &AtomicU64::new(0)).await?;
        assert_eq!(fs::read_to_string(path).await?, format!("{HEADER}{sample}"));
        assert_eq!(
            fs::read_to_string(backup).await?,
            format!("{HEADER}session=1 closed\n")
        );
        Ok(())
    }
}
