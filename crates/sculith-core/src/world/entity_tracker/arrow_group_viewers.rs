//! Route contended viewers to the ordinary pairing path without discarding
//! batching for unrelated viewers.

pub(super) enum Attempt {
    Continue,
    Contended,
    Stop,
}

pub(super) struct ViewerBatch<T> {
    /// End of the examined prefix; the remaining suffix uses ordinary pairing.
    pub(super) prefix: usize,
    /// Contended viewers within the prefix, kept in roster order.
    pub(super) deferred: Vec<T>,
}

impl<T> Default for ViewerBatch<T> {
    fn default() -> Self {
        Self {
            prefix: 0,
            deferred: Vec::new(),
        }
    }
}

pub(super) fn attempt_viewers<T: Clone>(
    viewers: &[T],
    defer_contended: bool,
    mut attempt: impl FnMut(&T) -> Attempt,
) -> ViewerBatch<T> {
    let mut result = ViewerBatch::default();
    for (index, viewer) in viewers.iter().enumerate() {
        match attempt(viewer) {
            Attempt::Continue => {}
            Attempt::Contended if defer_contended => result.deferred.push(viewer.clone()),
            Attempt::Contended | Attempt::Stop => break,
        }
        result.prefix = index + 1;
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn contention_only_retries_that_viewer_when_batching_a_group() {
        let mut visited = Vec::new();
        let result = attempt_viewers(&[1, 2, 3, 4, 5], true, |viewer| {
            visited.push(*viewer);
            match viewer {
                2 => Attempt::Contended,
                4 => Attempt::Stop,
                _ => Attempt::Continue,
            }
        });
        assert_eq!(visited, [1, 2, 3, 4]);
        assert_eq!(result.prefix, 3);
        assert_eq!(result.deferred, [2]);
    }

    #[test]
    fn single_actor_keeps_strict_prefix() {
        let mut visited = Vec::new();
        let result = attempt_viewers(&[1, 2, 3], false, |viewer| {
            visited.push(*viewer);
            if *viewer == 2 {
                Attempt::Contended
            } else {
                Attempt::Continue
            }
        });
        assert_eq!(visited, [1, 2]);
        assert_eq!(result.prefix, 1);
        assert!(result.deferred.is_empty());
    }

    #[test]
    fn a_contended_first_and_last_viewer_do_not_duplicate_the_middle() {
        let result = attempt_viewers(&[1, 2, 3], true, |viewer| {
            if *viewer == 2 {
                Attempt::Continue
            } else {
                Attempt::Contended
            }
        });
        assert_eq!(result.prefix, 3);
        assert_eq!(result.deferred, [1, 3]);
        assert!(ViewerBatch::<u8>::default().deferred.is_empty());
    }
}
