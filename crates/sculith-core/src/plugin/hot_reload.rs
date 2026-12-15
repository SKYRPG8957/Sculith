//! Internal preflight boundary for replacing an already-running Wasm plugin.

use std::path::{Path, absolute};

pub(super) async fn preflight_then_switch<T, E>(
    prepare: impl Future<Output = Result<T, E>>,
    switch: impl AsyncFnOnce(T) -> Result<(), E>,
) -> Result<(), E> {
    switch(prepare.await?).await
}

pub(super) fn same_plugin_path(left: &Path, right: &Path) -> bool {
    left == right
        || absolute(left).is_ok_and(|left| absolute(right).is_ok_and(|right| left == right))
}

pub(super) fn same_identity(active: Option<&str>, candidate: &str) -> bool {
    active.is_none_or(|active| active == candidate)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        cell::Cell,
        future::ready,
        task::{Context, Poll, Waker},
    };

    fn complete<F: Future>(future: F) -> Poll<F::Output> {
        std::pin::pin!(future)
            .as_mut()
            .poll(&mut Context::from_waker(Waker::noop()))
    }

    #[test]
    fn invalid_candidate_never_starts_switch() {
        let switched = Cell::new(false);
        let result = complete(preflight_then_switch(
            ready(Err::<u32, _>("invalid")),
            async |_candidate| {
                switched.set(true);
                Ok(())
            },
        ));
        assert_eq!(result, Poll::Ready(Err("invalid")));
        assert!(!switched.get());
    }

    #[test]
    fn only_passes_validated_candidate_to_switch_and_reports_its_failure() {
        let passed = Cell::new(0);
        let result = complete(preflight_then_switch(ready(Ok(42)), async |candidate| {
            passed.set(candidate);
            Err("stop failed")
        }));
        assert_eq!(result, Poll::Ready(Err("stop failed")));
        assert_eq!(passed.get(), 42);
    }

    #[test]
    fn normalizes_relative_watch_paths_and_rejects_a_renamed_candidate() -> std::io::Result<()> {
        let relative = std::path::Path::new("./plugins/test.wasm");
        let event = std::env::current_dir()?.join("plugins/test.wasm");
        assert!(same_plugin_path(relative, &event));
        assert!(!same_plugin_path(
            relative,
            &event.with_file_name("other.wasm")
        ));
        assert!(same_identity(Some("active"), "active"));
        assert!(!same_identity(Some("active"), "renamed"));
        assert!(same_identity(None, "new"));
        Ok(())
    }
}
