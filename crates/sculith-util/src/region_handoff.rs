//! Opt-in single-authority ownership handoff for one game region.
//!
//! Run this blocking store through one trusted coordinator on a local filesystem.
//! Hosts must quiesce before preparing and must fence all authoritative writes
//! through the current lease. This module does not run or route a distributed
//! world, authenticate hosts, expire leases, or provide network consensus.
use serde::{Deserialize, Serialize};
use std::{
    fs::{self, File, OpenOptions},
    io::{self, Read, Write},
    path::{Path, PathBuf},
    sync::atomic::{AtomicU64, Ordering},
};

pub const MAX_PAYLOAD: usize = 64 * 1024;
const MAX_CHECKPOINT: u64 = (MAX_PAYLOAD as u64) * 4 + 4096;
const VERSION: u32 = 1;
static TEMP_ID: AtomicU64 = AtomicU64::new(0);

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct Lease {
    region: u128,
    owner: u128,
    epoch: u64,
}

impl Lease {
    #[must_use]
    pub const fn owner(self) -> u128 {
        self.owner
    }

    #[must_use]
    pub const fn epoch(self) -> u64 {
        self.epoch
    }
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct Transfer {
    region: u128,
    source: u128,
    destination: u128,
    epoch: u64,
}

impl Transfer {
    #[must_use]
    pub const fn source(self) -> u128 {
        self.source
    }

    #[must_use]
    pub const fn destination(self) -> u128 {
        self.destination
    }

    #[must_use]
    pub const fn epoch(self) -> u64 {
        self.epoch
    }
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub enum View {
    Active(Lease),
    /// Neither host may mutate authoritative region state while frozen.
    Transferring(Transfer),
}

#[derive(Debug, Deserialize, Serialize)]
pub struct Snapshot {
    version: u32,
    pub view: View,
    pub payload: Vec<u8>,
}

#[derive(Debug)]
pub enum Error {
    Storage(io::Error),
    Format(serde_json::Error),
    /// The replacement succeeded but synchronization failed. Re-inspect,
    /// and do not grant authority based on an unconfirmed transition.
    CommitUncertain(io::Error),
    NotFound,
    AlreadyInitialized,
    Fenced,
    InvalidTarget,
    InvalidSnapshot,
    TooLarge,
    EpochExhausted,
}

impl From<io::Error> for Error {
    fn from(value: io::Error) -> Self {
        Self::Storage(value)
    }
}

impl From<serde_json::Error> for Error {
    fn from(value: serde_json::Error) -> Self {
        Self::Format(value)
    }
}

pub struct HandoffStore {
    path: PathBuf,
    region: u128,
}

impl HandoffStore {
    #[must_use]
    pub const fn new(path: PathBuf, region: u128) -> Self {
        Self { path, region }
    }

    pub fn inspect(&self) -> Result<Snapshot, Error> {
        let _guard = self.lock()?;
        let snapshot = self.read()?.ok_or(Error::NotFound)?;
        // Recover a replacement whose directory synchronization may have failed.
        self.sync_directory()?;
        Ok(snapshot)
    }

    pub fn initialize(&self, owner: u128, initial: &[u8]) -> Result<Lease, Error> {
        check_payload(initial)?;
        let _guard = self.lock()?;
        if self.read()?.is_some() {
            return Err(Error::AlreadyInitialized);
        }
        let lease = Lease {
            region: self.region,
            owner,
            epoch: 1,
        };
        self.publish(View::Active(lease), initial)?;
        Ok(lease)
    }

    /// Fenced authoritative write. Validity is checked under the commit lock.
    pub fn write(&self, lease: Lease, payload: &[u8]) -> Result<(), Error> {
        check_payload(payload)?;
        let _guard = self.lock()?;
        self.require(View::Active(lease))?;
        self.publish(View::Active(lease), payload)
    }

    /// The source quiesces before this and provides its final bounded state.
    /// On success its old lease is permanently invalid.
    pub fn prepare(
        &self,
        lease: Lease,
        destination: u128,
        payload: &[u8],
    ) -> Result<Transfer, Error> {
        check_payload(payload)?;
        if lease.owner == destination {
            return Err(Error::InvalidTarget);
        }
        let _guard = self.lock()?;
        self.require(View::Active(lease))?;
        let transfer = Transfer {
            region: self.region,
            source: lease.owner,
            destination,
            epoch: next_epoch(lease.epoch)?,
        };
        // Don't leave a durable transfer that can never be claimed/cancelled.
        next_epoch(transfer.epoch)?;
        self.publish(View::Transferring(transfer), payload)?;
        Ok(transfer)
    }

    pub fn claim(&self, transfer: Transfer, destination: u128) -> Result<Lease, Error> {
        if destination != transfer.destination {
            return Err(Error::Fenced);
        }
        self.resolve(transfer, destination)
    }

    pub fn cancel(&self, transfer: Transfer, source: u128) -> Result<Lease, Error> {
        if source != transfer.source {
            return Err(Error::Fenced);
        }
        self.resolve(transfer, source)
    }

    fn resolve(&self, transfer: Transfer, owner: u128) -> Result<Lease, Error> {
        let _guard = self.lock()?;
        let snapshot = self.require(View::Transferring(transfer))?;
        let lease = Lease {
            region: self.region,
            owner,
            epoch: next_epoch(transfer.epoch)?,
        };
        self.publish(View::Active(lease), &snapshot.payload)?;
        Ok(lease)
    }

    fn require(&self, view: View) -> Result<Snapshot, Error> {
        let current = self.read()?.ok_or(Error::NotFound)?;
        if current.view != view {
            return Err(Error::Fenced);
        }
        Ok(current)
    }

    fn lock(&self) -> Result<File, Error> {
        let mut name = self
            .path
            .file_name()
            .ok_or(Error::InvalidSnapshot)?
            .to_os_string();
        name.push(".lock");
        let lock = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(self.path.with_file_name(name))?;
        lock.lock()?;
        Ok(lock)
    }

    fn read(&self) -> Result<Option<Snapshot>, Error> {
        let file = match File::open(&self.path) {
            Ok(file) => file,
            Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(err) => return Err(err.into()),
        };
        let mut bytes = Vec::new();
        file.take(MAX_CHECKPOINT + 1).read_to_end(&mut bytes)?;
        if bytes.len() as u64 > MAX_CHECKPOINT {
            return Err(Error::InvalidSnapshot);
        }
        let snapshot: Snapshot = serde_json::from_slice(&bytes)?;
        let valid_view = match snapshot.view {
            View::Active(lease) => lease.region == self.region && lease.epoch > 0,
            View::Transferring(transfer) => {
                transfer.region == self.region
                    && (2..u64::MAX).contains(&transfer.epoch)
                    && transfer.source != transfer.destination
            }
        };
        if snapshot.version != VERSION || !valid_view || snapshot.payload.len() > MAX_PAYLOAD {
            return Err(Error::InvalidSnapshot);
        }
        Ok(Some(snapshot))
    }

    fn publish(&self, view: View, payload: &[u8]) -> Result<(), Error> {
        let encoded = serde_json::to_vec(&Snapshot {
            version: VERSION,
            view,
            payload: payload.to_vec(),
        })?;
        let temp = self.parent().join(format!(
            ".sculith-handoff-{}-{}.tmp",
            std::process::id(),
            TEMP_ID.fetch_add(1, Ordering::Relaxed)
        ));
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&temp)?;
        let written = file.write_all(&encoded).and_then(|()| file.sync_all());
        drop(file);
        let replaced = written.and_then(|()| fs::rename(&temp, &self.path));
        if replaced.is_err() {
            let _ = fs::remove_file(&temp);
        }
        replaced?;
        self.sync_directory()
    }

    fn parent(&self) -> &Path {
        self.path
            .parent()
            .filter(|path| !path.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."))
    }

    fn sync_directory(&self) -> Result<(), Error> {
        #[cfg(unix)]
        File::open(self.parent())
            .and_then(|directory| directory.sync_all())
            .map_err(Error::CommitUncertain)?;
        Ok(())
    }
}

fn next_epoch(epoch: u64) -> Result<u64, Error> {
    epoch.checked_add(1).ok_or(Error::EpochExhausted)
}

const fn check_payload(payload: &[u8]) -> Result<(), Error> {
    if payload.len() > MAX_PAYLOAD {
        return Err(Error::TooLarge);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn prepared_handoff_fences_the_old_owner_across_coordinator_restart() -> Result<(), Error> {
        let directory =
            std::env::temp_dir().join(format!("sculith-region-handoff-{}", std::process::id()));
        std::fs::create_dir_all(&directory)?;
        let path = directory.join("region.json");
        let region = 12;
        let source = 42;
        let destination = 44;
        let store = HandoffStore::new(path.clone(), region);
        let active = store.initialize(source, b"start")?;
        let transfer = store.prepare(active, destination, b"frozen")?;
        assert!(matches!(store.write(active, b"stale"), Err(Error::Fenced)));
        assert!(matches!(store.claim(transfer, source), Err(Error::Fenced)));
        drop(store);
        let store = HandoffStore::new(path, region);
        let current = store.inspect()?;
        assert_eq!(current.view, View::Transferring(transfer));
        assert_eq!(current.payload, b"frozen");
        let next = store.claim(transfer, destination)?;
        assert_eq!(next.owner, destination);
        assert!(next.epoch > transfer.epoch && transfer.epoch > active.epoch);
        assert!(matches!(
            store.claim(transfer, destination),
            Err(Error::Fenced)
        ));
        assert!(matches!(store.write(active, b"stale"), Err(Error::Fenced)));
        store.write(next, b"next")?;
        assert_eq!(store.inspect()?.payload, b"next");
        std::fs::remove_dir_all(directory)?;
        Ok(())
    }

    #[test]
    fn aborted_transfer_does_not_restore_the_old_epoch_or_admit_a_stale_claim() -> Result<(), Error>
    {
        let directory =
            std::env::temp_dir().join(format!("sculith-region-cancel-{}", std::process::id()));
        std::fs::create_dir_all(&directory)?;
        let store = HandoffStore::new(directory.join("region.json"), 66);
        let orig = store.initialize(1, b"first")?;
        assert!(matches!(
            store.prepare(orig, 2, &vec![0; MAX_PAYLOAD + 1]),
            Err(Error::TooLarge)
        ));
        assert_eq!(store.inspect()?.view, View::Active(orig));
        let transfer = store.prepare(orig, 2, b"frozen")?;
        let active = store.cancel(transfer, 1)?;
        assert_eq!(active.owner, 1);
        assert!(active.epoch > transfer.epoch && transfer.epoch > orig.epoch);
        assert!(matches!(store.claim(transfer, 2), Err(Error::Fenced)));
        assert!(matches!(store.write(orig, b"stale"), Err(Error::Fenced)));
        assert_eq!(store.inspect()?.payload, b"frozen");
        std::fs::remove_dir_all(directory)?;
        Ok(())
    }
    #[test]
    fn competing_claim_and_cancel_cannot_both_win() -> Result<(), Error> {
        let directory =
            std::env::temp_dir().join(format!("sculith-region-race-{}", std::process::id()));
        fs::create_dir_all(&directory)?;
        let path = directory.join("region.json");
        let first = HandoffStore::new(path.clone(), 21);
        let second = HandoffStore::new(path.clone(), 21);
        let lease = first.initialize(101, b"initial")?;
        let ticket = first.prepare(lease, 202, b"latest")?;
        let ready = std::sync::Barrier::new(2);
        let (claim, cancel) = std::thread::scope(|scope| {
            // std::thread::scope lets both test clients contend on independent file handles.
            let claim = scope.spawn(|| {
                ready.wait();
                first.claim(ticket, ticket.destination())
            });
            ready.wait();
            let cancel = second.cancel(ticket, ticket.source());
            (claim.join(), cancel)
        });
        let claim = claim.map_err(|_| Error::Storage(io::Error::other("claim worker failed")))?;
        let winner = match (claim, cancel) {
            (Ok(lease), Err(Error::Fenced)) => {
                assert_eq!(lease.owner(), 202);
                lease
            }
            (Err(Error::Fenced), Ok(lease)) => {
                assert_eq!(lease.owner(), 101);
                lease
            }
            _ => return Err(Error::Fenced),
        };
        assert!(winner.epoch() > ticket.epoch());
        assert_eq!(first.inspect()?.view, View::Active(winner));
        assert!(matches!(
            HandoffStore::new(path, 22).inspect(),
            Err(Error::InvalidSnapshot)
        ));
        fs::remove_dir_all(directory)?;
        Ok(())
    }
}
