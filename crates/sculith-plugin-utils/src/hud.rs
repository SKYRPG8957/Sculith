//! Compose an action bar from several independent systems inside one plugin.

use std::{collections::BTreeMap, fmt, num::NonZeroU64};

/// Number of independently submitted messages allowed per player.
pub const MAX_SOURCES: usize = 32;
/// Maximum UTF-8 payload size per action-bar message.
pub const MAX_TEXT_BYTES: usize = 512;

/// An attempted HUD message update was rejected without changing the HUD.
#[derive(Debug, Clone, Copy, Eq, PartialEq)]
pub enum HudError {
    /// The empty string is reserved for clearing the action bar.
    EmptyText,
    /// The text exceeds the UTF-8 byte budget.
    TextTooLong,
    /// There are already too many independent message sources.
    TooManySources,
}

impl fmt::Display for HudError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::EmptyText => f.write_str("HUD text is empty; remove the source to clear it"),
            Self::TextTooLong => write!(f, "HUD text exceeds {MAX_TEXT_BYTES} bytes"),
            Self::TooManySources => write!(f, "HUD exceeds {MAX_SOURCES} concurrent sources"),
        }
    }
}

impl std::error::Error for HudError {}

/// A rendering change. An unchanged HUD does not yield a frame.
#[derive(Debug, Clone, Copy, Eq, PartialEq)]
pub enum HudFrame<'a> {
    /// Replace the action bar with the active text.
    Show(&'a str),
    /// Clear the action bar after the last entry disappears.
    Clear,
}

struct Message {
    priority: i16,
    text: String,
    expires_at: Option<u64>,
}

/// A per-player action-bar compositor for the existing cross-edition player HUD.
///
/// Store one instance per connected player and drop it on disconnect. Only one
/// compositor should own a player's action bar within a plugin.
pub struct ActionBarHud {
    sources: BTreeMap<u32, Message>,
    displayed: Option<(u64, String)>,
    refresh_ticks: NonZeroU64,
    now: u64,
}

impl ActionBarHud {
    /// Creates a HUD with a periodic refresh interval in plugin ticks.
    ///
    /// Callers should choose an interval shorter than the client's action-bar
    /// timeout. The HUD never assumes a specific client or server tick rate.
    #[must_use]
    pub const fn new(refresh_ticks: NonZeroU64) -> Self {
        Self {
            sources: BTreeMap::new(),
            displayed: None,
            refresh_ticks,
            now: 0,
        }
    }

    /// Sets or replaces a source. Higher priorities win, with the smallest
    /// source number breaking ties. A deadline is exclusive in the clock
    /// supplied to [`Self::frame`]; use `None` for a persistent message.
    ///
    /// # Errors
    /// Rejects an empty or oversized message, or a new source beyond capacity.
    pub fn set(
        &mut self,
        source: u32,
        priority: i16,
        text: &str,
        expires_at: Option<u64>,
    ) -> Result<(), HudError> {
        if text.is_empty() {
            return Err(HudError::EmptyText);
        }
        if text.len() > MAX_TEXT_BYTES {
            return Err(HudError::TextTooLong);
        }
        if let Some(message) = self.sources.get_mut(&source) {
            text.clone_into(&mut message.text);
            message.priority = priority;
            message.expires_at = expires_at;
        } else {
            if self.sources.len() >= MAX_SOURCES {
                return Err(HudError::TooManySources);
            }
            self.sources.insert(
                source,
                Message {
                    priority,
                    text: text.to_owned(),
                    expires_at,
                },
            );
        }
        Ok(())
    }

    /// Removes one source. The next frame falls back to the next winner or clears.
    pub fn remove(&mut self, source: u32) {
        self.sources.remove(&source);
    }

    /// Computes and records the next render frame; dispatch it immediately.
    ///
    /// A backward clock sample is clamped to the previous tick. This keeps
    /// refresh intervals and deadline pruning consistent across callbacks.
    #[must_use]
    pub fn frame(&mut self, tick: u64) -> Option<HudFrame<'_>> {
        self.now = self.now.max(tick);
        self.sources
            .retain(|_, message| message.expires_at.is_none_or(|end| end > self.now));
        // BTreeMap visits the lowest source number first; keep it on ties.
        let winner = self.sources.values().reduce(|winner, contender| {
            if contender.priority > winner.priority {
                contender
            } else {
                winner
            }
        });
        if let Some(winner) = winner {
            let text = winner.text.as_str();
            if let Some((last, displayed)) = &mut self.displayed {
                if displayed == text && self.now - *last < self.refresh_ticks.get() {
                    return None;
                }
                *last = self.now;
                text.clone_into(displayed);
            } else {
                self.displayed = Some((self.now, text.to_owned()));
            }
            Some(HudFrame::Show(text))
        } else {
            self.displayed.take().map(|_| HudFrame::Clear)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn priority_expiry_fallback_and_clear() -> Result<(), HudError> {
        let mut hud = ActionBarHud::new(NonZeroU64::MIN);
        hud.set(5, 0, "quiet", None)?;
        hud.set(8, 10, "second", Some(11))?;
        hud.set(2, 10, "first", Some(11))?;
        assert_eq!(hud.frame(10), Some(HudFrame::Show("first")));
        assert_eq!(hud.frame(11), Some(HudFrame::Show("quiet")));
        hud.remove(5);
        assert_eq!(hud.frame(12), Some(HudFrame::Clear));
        assert_eq!(hud.frame(13), None);
        Ok(())
    }

    #[test]
    fn duplicate_changes_do_not_spam_but_refresh_before_client_timeout() -> Result<(), HudError> {
        let mut hud = ActionBarHud::new(NonZeroU64::new(20).unwrap_or(NonZeroU64::MIN));
        assert_eq!(hud.frame(9), None);
        hud.set(1, 0, "fuel", None)?;
        assert_eq!(hud.frame(10), Some(HudFrame::Show("fuel")));
        hud.set(2, 1, "fuel", None)?;
        assert_eq!(hud.frame(11), None);
        assert_eq!(hud.frame(29), None);
        assert_eq!(hud.frame(30), Some(HudFrame::Show("fuel")));
        hud.set(2, 1, "new", None)?;
        assert_eq!(hud.frame(31), Some(HudFrame::Show("new")));
        Ok(())
    }

    #[test]
    fn backward_callback_does_not_restore_an_expired_source() -> Result<(), HudError> {
        let mut hud = ActionBarHud::new(NonZeroU64::MIN);
        hud.set(1, 1, "deadline", Some(3))?;
        assert_eq!(hud.frame(2), Some(HudFrame::Show("deadline")));
        assert_eq!(hud.frame(3), Some(HudFrame::Clear));
        hud.set(1, 1, "late callback", Some(3))?;
        assert_eq!(hud.frame(2), None);
        Ok(())
    }

    #[test]
    fn rejected_updates_preserve_existing_state() -> Result<(), HudError> {
        let mut hud = ActionBarHud::new(NonZeroU64::MIN);
        for source in 0..32 {
            hud.set(source, 0, "existing", None)?;
        }
        assert_eq!(hud.set(32, 0, "new", None), Err(HudError::TooManySources));
        assert_eq!(hud.set(0, 0, "", None), Err(HudError::EmptyText));
        let oversize_utf8 = "가".repeat(MAX_TEXT_BYTES / 3 + 1);
        assert_eq!(
            hud.set(0, 0, &oversize_utf8, None),
            Err(HudError::TextTooLong)
        );
        assert_eq!(hud.frame(0), Some(HudFrame::Show("existing")));
        hud.set(0, 0, "replacement", None)?;
        assert_eq!(hud.frame(0), Some(HudFrame::Show("replacement")));
        Ok(())
    }
}
