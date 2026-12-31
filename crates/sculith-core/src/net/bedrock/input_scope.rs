//! Keep failures confined to one client while decoding or building an uncommitted plan.
//! The panic hook runs *before* `catch_unwind`, including on the server's tick thread.
use super::{BedrockClient, DisconnectReason};
use std::{
    cell::Cell,
    io,
    panic::{AssertUnwindSafe, catch_unwind},
};

thread_local! {
    static READING: Cell<bool> = const { Cell::new(false) };
}

/// Only for the server panic hook. The guard never crosses an await or a thread handoff.
#[must_use]
pub fn reading_client_input() -> bool {
    READING.get()
}

fn checked<T>(read: impl FnOnce() -> T) -> Result<T, ()> {
    let prior = READING.replace(true);
    let outcome = catch_unwind(AssertUnwindSafe(read));
    READING.set(prior);
    outcome.map_err(|_| ())
}

impl BedrockClient {
    /// Do not run a commit, a plugin callback or a world change inside this guard.
    pub(super) fn check_input<T>(&self, read: impl FnOnce() -> T) -> Result<T, ()> {
        checked(read).inspect_err(|()| {
            self.try_kick(
                DisconnectReason::BadPacket,
                "Could not process client input".into(),
            );
        })
    }

    pub(super) fn read_input<T>(&self, read: impl FnOnce() -> io::Result<T>) -> io::Result<T> {
        self.check_input(read)
            .map_err(|()| io::Error::other("Bedrock input decoder failed"))?
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_current_input_read_is_isolated() {
        assert!(!reading_client_input());
        let nested = checked(|| {
            assert!(reading_client_input());
            let failed = checked::<()>(|| std::panic::resume_unwind(Box::new(())));
            assert!(failed.is_err());
            assert!(reading_client_input());
            std::thread::spawn(reading_client_input).join().ok()
        });
        assert_eq!(nested, Ok(Some(false)));
        assert!(!reading_client_input());
        assert!(checked::<()>(|| std::panic::resume_unwind(Box::new(()))).is_err());
        assert!(!reading_client_input());
        assert_eq!(checked(|| 5), Ok(5));
    }

    #[tokio::test]
    async fn interrupted_plan_closes_only_its_connection() -> Result<(), Box<dyn std::error::Error>>
    {
        let folder = tempfile::tempdir()?;
        let (_server, world, _player, client) = super::super::play_input_session(&folder).await;
        let ordinary = client.read_input::<()>(|| Err(io::ErrorKind::UnexpectedEof.into()));
        assert!(ordinary.is_err());
        assert!(!client.is_closed());
        let interrupted = client.check_input::<()>(|| std::panic::resume_unwind(Box::new(())));
        assert!(interrupted.is_err());
        assert!(client.is_closed());
        assert!(!reading_client_input());
        world.level.shutdown().await;
        Ok(())
    }
}
