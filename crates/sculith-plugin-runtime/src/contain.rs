//! Keeps a panic in the server code that serves a plugin from ending the server.

use std::{
    any::Any,
    cell::Cell,
    future::{Future, poll_fn},
    panic::{AssertUnwindSafe, catch_unwind},
    pin::pin,
    task::Poll,
};

thread_local! {
    static SERVING_PLUGIN: Cell<bool> = const { Cell::new(false) };
}

/// Whether this thread is running code for a plugin, where a panic ends the call and not the server.
///
/// The panic hook needs this because it runs before the panic is caught.
#[must_use]
pub fn serving_plugin() -> bool {
    SERVING_PLUGIN.get()
}

struct Scope(bool);

impl Scope {
    fn enter() -> Self {
        Self(SERVING_PLUGIN.replace(true))
    }
}

impl Drop for Scope {
    fn drop(&mut self) {
        SERVING_PLUGIN.set(self.0);
    }
}

/// Runs `operation` and returns the message of a panic as the error.
pub fn contain_sync<R>(operation: impl FnOnce() -> R) -> Result<R, String> {
    let _scope = Scope::enter();
    catch_unwind(AssertUnwindSafe(operation)).map_err(|payload| panic_message(payload.as_ref()))
}

/// Runs `operation` and returns the message of a panic as the error.
pub async fn contain<R>(operation: impl Future<Output = R>) -> Result<R, String> {
    let mut operation = pin!(operation);
    poll_fn(
        |context| match contain_sync(|| operation.as_mut().poll(context)) {
            Ok(Poll::Pending) => Poll::Pending,
            Ok(Poll::Ready(output)) => Poll::Ready(Ok(output)),
            Err(message) => Poll::Ready(Err(message)),
        },
    )
    .await
}

fn panic_message(payload: &(dyn Any + Send)) -> String {
    payload.downcast_ref::<&str>().map_or_else(
        || {
            payload
                .downcast_ref::<String>()
                .cloned()
                .unwrap_or_else(|| "unknown panic payload".to_owned())
        },
        |message| (*message).to_owned(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn only_the_code_of_the_call_is_marked_and_contained() {
        assert!(!serving_plugin());
        let output = contain(async {
            assert!(serving_plugin());
            tokio::task::yield_now().await;
            let failed: Result<(), _> =
                contain_sync(|| std::panic::resume_unwind(Box::new("inner")));
            assert!(serving_plugin());
            failed
        });
        let other = async {
            // Polled between the two halves of the call, on the same thread.
            assert!(!serving_plugin());
        };
        let (output, ()) = tokio::join!(output, other);
        assert_eq!(output, Ok(Err("inner".to_owned())));
        assert!(!serving_plugin());

        let failed: Result<(), _> = contain(async {
            tokio::task::yield_now().await;
            std::panic::resume_unwind(Box::new("outer".to_owned()))
        })
        .await;
        assert_eq!(failed, Err("outer".to_owned()));
        assert!(!serving_plugin());
    }
}
