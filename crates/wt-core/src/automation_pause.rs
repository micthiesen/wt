//! The global automation pause. Every reader of it asks [`GlobalPause`], so
//! an end time lapses for all of them at once, with nothing written.

use std::collections::BTreeSet;

#[derive(Clone, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(default)]
pub struct GlobalPause {
    pub paused: bool,
    /// When the pause ends by itself, in Unix milliseconds.
    pub until_ms: Option<i64>,
    /// Slugs of the worktrees it leaves running.
    pub except: BTreeSet<String>,
}

impl GlobalPause {
    /// Whether the pause holds anything at `now_ms`.
    pub fn active(&self, now_ms: i64) -> bool {
        self.paused && self.until_ms.is_none_or(|until| now_ms < until)
    }

    /// Whether it holds what concerns this worktree (or `_fleet`, the
    /// manager's), which no exception names.
    pub fn holds(&self, slug: &str, now_ms: i64) -> bool {
        self.active(now_ms) && !self.except.contains(slug)
    }

    /// Whether it holds everything: active with no exceptions.
    pub fn holds_everything(&self, now_ms: i64) -> bool {
        self.active(now_ms) && self.except.is_empty()
    }

    /// The pause the board's `A` sets or clears: no end time, no exceptions.
    pub fn toggled(paused: bool) -> Self {
        Self {
            paused,
            ..Self::default()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_end_time_lapses_the_pause_and_exceptions_run() {
        let pause = GlobalPause {
            paused: true,
            until_ms: Some(100),
            except: BTreeSet::from(["kept".to_owned()]),
        };
        assert!(pause.holds("other", 99));
        assert!(!pause.holds("kept", 99));
        assert!(!pause.holds_everything(99));
        assert!(!pause.active(100));
        assert!(!pause.holds("other", 100));
        assert!(GlobalPause::toggled(true).holds_everything(i64::MAX));
        assert!(!GlobalPause::default().active(0));
    }
}
