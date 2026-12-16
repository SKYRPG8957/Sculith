//! Run in a separate harness so child creation does not race unit-test writer locks.
use sculith_util::{
    virtual_journal::{JournalError, VirtualJournal},
    virtual_objects::{Outcome, Position},
};
use std::{
    fs,
    io::{self, Read, Write},
    path::PathBuf,
    time::{SystemTime, UNIX_EPOCH},
};

fn unique_dir() -> Result<PathBuf, JournalError> {
    let nonce = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_err(|err| JournalError::Storage(io::Error::other(err)))?
        .as_nanos();
    let dir = std::env::temp_dir().join(format!(
        "sculith-virtual-crash-{}-{nonce}",
        std::process::id()
    ));
    fs::create_dir(&dir).map_err(JournalError::Storage)?;
    Ok(dir)
}

const CRASH_FIXTURE: &str = "SCULITH_TEST_JOURNAL_CRASH_FIXTURE";
const CRASH_NAMESPACE: u128 = 734;
const CRASH_OBJECT: u128 = 49;
const COMMITTED: &str = "sculith-journal:arrival-durable";

#[test]
fn crash_fixture_writer() -> Result<(), JournalError> {
    let Some(path) = std::env::var_os(CRASH_FIXTURE) else {
        return Ok(());
    };
    let mut journal = VirtualJournal::open(PathBuf::from(path), CRASH_NAMESPACE, 1)?;
    let start = Position { x: 0, y: 64, z: 0 };
    let end = Position { x: 1, y: 65, z: 0 };
    let rev = journal.register(CRASH_OBJECT, start)?;
    let rev = journal.set_data(CRASH_OBJECT, rev, b"transport-payload".to_vec())?;
    let rev = journal.route_spatial(CRASH_OBJECT, rev, end)?;
    let mut sampled_terrain = false;
    let update = journal.step(CRASH_OBJECT, rev, |_, _| {
        sampled_terrain = true;
        None
    })?;
    assert_eq!(update.outcome, Outcome::Arrived);
    assert!(!sampled_terrain);
    let mut stdout = io::stdout().lock();
    writeln!(stdout, "{COMMITTED}").map_err(JournalError::Storage)?;
    stdout.flush().map_err(JournalError::Storage)?;
    drop(stdout);
    // Keep the writer lock open. Only the parent terminates this process.
    let mut stop = [0; 1];
    io::stdin()
        .read_exact(&mut stop)
        .map_err(JournalError::Storage)?;
    drop(journal);
    Ok(())
}

#[test]
fn forced_exit_preserves_arrival_until_recovery_ack() -> Result<(), JournalError> {
    use std::{
        io::{BufRead, BufReader},
        process::{Command, Stdio},
        sync::mpsc,
        thread,
        time::Duration,
    };

    let dir = unique_dir()?;
    let path = dir.join("checkpoint.json");
    let mut child = Command::new(std::env::current_exe().map_err(JournalError::Storage)?)
        .args(["--exact", "crash_fixture_writer", "--nocapture"])
        .env(CRASH_FIXTURE, &path)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .map_err(JournalError::Storage)?;
    let Some(log) = child.stdout.take() else {
        let _ = child.kill();
        let _ = child.wait();
        return Err(JournalError::Storage(io::Error::other(
            "missing fixture stdout",
        )));
    };
    let (send, recv) = mpsc::channel();
    let read_log = thread::spawn(move || {
        for line in BufReader::new(log).lines().map_while(Result::ok) {
            if line == COMMITTED {
                let _ = send.send(());
                break;
            }
        }
    });
    let marker = recv.recv_timeout(Duration::from_secs(10));
    let live_lock = marker.is_ok()
        && matches!(
            VirtualJournal::open(path.clone(), CRASH_NAMESPACE, 1),
            Err(JournalError::Storage(_))
        );
    let kill = child.kill();
    let status = child.wait();
    assert!(read_log.join().is_ok(), "fixture log reader panicked");
    assert!(marker.is_ok(), "fixture never committed: {marker:?}");
    assert!(live_lock, "reopen must not acquire the live writer lock");
    kill.map_err(JournalError::Storage)?;
    assert!(!status.map_err(JournalError::Storage)?.success());

    let mut recovered = VirtualJournal::open(path.clone(), CRASH_NAMESPACE, 1)?;
    let pending = recovered.pending()?;
    assert_eq!(pending.len(), 1);
    let event = pending[0];
    assert_eq!(event.id.object, CRASH_OBJECT);
    assert_eq!(event.position, Position { x: 1, y: 65, z: 0 });
    assert_eq!(
        recovered.data(CRASH_OBJECT)?,
        Some(b"transport-payload".as_slice())
    );
    assert_eq!(
        recovered
            .step(CRASH_OBJECT, event.id.revision, |_, _| None)?
            .outcome,
        Outcome::Idle
    );
    assert_eq!(recovered.pending()?, &[event]);
    assert!(recovered.acknowledge(event.id)?);
    drop(recovered);

    let mut again = VirtualJournal::open(path, CRASH_NAMESPACE, 1)?;
    assert!(again.pending()?.is_empty());
    assert!(!again.acknowledge(event.id)?);
    drop(again);
    fs::remove_dir_all(dir).map_err(JournalError::Storage)?;
    Ok(())
}
