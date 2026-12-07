//! [service] keep_awake: while a timed watch is due within the window, the
//! process that runs the engine holds off the machine's idle sleep, and
//! lets go once none is. The assertion itself is a child process
//! (`wt_platform::idle_sleep`), behind a seam so the window logic is tested
//! without one.

use wt_core::watch::Delay;

/// What starts an idle-sleep assertion.
pub trait Inhibitor {
    type Hold;
    /// `Ok(None)`: this machine has no way to hold one.
    fn hold(&mut self) -> std::io::Result<Option<Self::Hold>>;
    /// Whether a hold still holds (its child has not exited).
    fn alive(&mut self, hold: &mut Self::Hold) -> bool;
}

/// The real assertion, tied to this process's lifetime.
pub struct SystemInhibitor;

impl Inhibitor for SystemInhibitor {
    type Hold = wt_platform::idle_sleep::IdleSleepHold;

    fn hold(&mut self) -> std::io::Result<Option<Self::Hold>> {
        wt_platform::idle_sleep::IdleSleepHold::start(std::process::id())
    }

    fn alive(&mut self, hold: &mut Self::Hold) -> bool {
        hold.alive()
    }
}

/// After a failed start, how long before trying again: a broken
/// `systemd-inhibit` should not be spawned every second.
const RETRY_MS: i64 = 60_000;

pub struct KeepAwake<I: Inhibitor> {
    window_ms: Option<i64>,
    inhibitor: I,
    held: Option<I::Hold>,
    unavailable: bool,
    retry_at_ms: Option<i64>,
    warned: bool,
}

impl<I: Inhibitor> KeepAwake<I> {
    pub fn new(window: Option<Delay>, inhibitor: I) -> Self {
        Self {
            window_ms: window.map(Delay::as_ms),
            inhibitor,
            held: None,
            unavailable: false,
            retry_at_ms: None,
            warned: false,
        }
    }

    pub fn holding(&self) -> bool {
        self.held.is_some()
    }

    /// Hold while `next_due_ms` is within the window of `now_ms` (or past:
    /// a watch not yet judged met), release otherwise. At most one hold at
    /// a time.
    pub fn update(&mut self, next_due_ms: Option<i64>, now_ms: i64) {
        let Some(window) = self.window_ms else {
            return;
        };
        let wanted = next_due_ms.is_some_and(|due| due.saturating_sub(now_ms) <= window);
        if !wanted {
            if self.held.take().is_some() {
                tracing::info!(
                    "no timed watch is due within [service] keep_awake: idle sleep is allowed again"
                );
            }
            return;
        }
        if let Some(hold) = self.held.as_mut() {
            if self.inhibitor.alive(hold) {
                return;
            }
            self.held = None;
            self.retry_at_ms = Some(now_ms.saturating_add(RETRY_MS));
            self.warn("the idle-sleep assertion for [service] keep_awake exited");
            return;
        }
        if self.unavailable || self.retry_at_ms.is_some_and(|at| now_ms < at) {
            return;
        }
        match self.inhibitor.hold() {
            Ok(Some(hold)) => {
                self.held = Some(hold);
                self.retry_at_ms = None;
                tracing::info!(
                    due_in_ms = next_due_ms.unwrap_or(now_ms).saturating_sub(now_ms),
                    "a timed watch is due within [service] keep_awake: holding off idle sleep"
                );
            }
            Ok(None) => {
                self.unavailable = true;
                tracing::warn!(
                    "[service] keep_awake cannot hold off idle sleep here: no caffeinate (macOS) or systemd-inhibit (Linux)"
                );
            }
            Err(error) => {
                self.retry_at_ms = Some(now_ms.saturating_add(RETRY_MS));
                self.warn(&format!(
                    "cannot start the idle-sleep assertion for [service] keep_awake: {error}"
                ));
            }
        }
    }

    fn warn(&mut self, text: &str) {
        if std::mem::replace(&mut self.warned, true) {
            tracing::debug!("{text}");
        } else {
            tracing::warn!("{text}");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{cell::Cell, rc::Rc};

    /// Counts live holds; a hold is one child.
    #[derive(Default, Clone)]
    struct Fake {
        started: Rc<Cell<u32>>,
        live: Rc<Cell<u32>>,
        unavailable: bool,
    }

    struct FakeHold {
        live: Rc<Cell<u32>>,
        dead: bool,
    }

    impl Drop for FakeHold {
        fn drop(&mut self) {
            if !self.dead {
                self.live.set(self.live.get() - 1);
            }
        }
    }

    impl Inhibitor for Fake {
        type Hold = FakeHold;
        fn hold(&mut self) -> std::io::Result<Option<FakeHold>> {
            if self.unavailable {
                return Ok(None);
            }
            self.started.set(self.started.get() + 1);
            self.live.set(self.live.get() + 1);
            Ok(Some(FakeHold {
                live: self.live.clone(),
                dead: false,
            }))
        }
        fn alive(&mut self, hold: &mut FakeHold) -> bool {
            !hold.dead
        }
    }

    const MINUTE: i64 = 60_000;

    #[test]
    fn the_window_opens_holds_once_and_closes() {
        let fake = Fake::default();
        let mut awake = KeepAwake::new(Delay::from_ms(30 * MINUTE), fake.clone());
        // Due in an hour: outside the window.
        awake.update(Some(60 * MINUTE), 0);
        assert!(!awake.holding());
        // The window opens; every pass after keeps the one hold.
        for now in [30 * MINUTE, 31 * MINUTE, 59 * MINUTE, 60 * MINUTE + 500] {
            awake.update(Some(60 * MINUTE), now);
            assert!(awake.holding());
        }
        assert_eq!((fake.started.get(), fake.live.get()), (1, 1));
        // Met and delivered: nothing is due, the hold goes.
        awake.update(None, 61 * MINUTE);
        assert!(!awake.holding());
        assert_eq!(fake.live.get(), 0);
        // A later wake opens it again with a new hold, still one at a time.
        awake.update(Some(90 * MINUTE), 70 * MINUTE);
        awake.update(Some(90 * MINUTE), 71 * MINUTE);
        assert_eq!((fake.started.get(), fake.live.get()), (2, 1));
        // The engine goes (a stop, or the in-place restart's drain): the
        // hold goes with it, so the next engine starts the only one.
        drop(awake);
        assert_eq!(fake.live.get(), 0);
    }

    #[test]
    fn unset_or_unavailable_holds_nothing() {
        let fake = Fake::default();
        let mut off = KeepAwake::new(None, fake.clone());
        off.update(Some(0), 0);
        assert_eq!(fake.started.get(), 0);
        let none = Fake {
            unavailable: true,
            ..Fake::default()
        };
        let mut awake = KeepAwake::new(Delay::from_ms(MINUTE), none);
        awake.update(Some(0), 0);
        awake.update(Some(0), 1000);
        assert!(!awake.holding());
    }

    /// A child that died is replaced, but not on every pass.
    #[test]
    fn a_dead_hold_is_replaced_after_a_pause() {
        let fake = Fake::default();
        let mut awake = KeepAwake::new(Delay::from_ms(MINUTE), fake.clone());
        awake.update(Some(0), 0);
        let hold = awake.held.as_mut().unwrap();
        hold.dead = true;
        fake.live.set(0);
        awake.update(Some(0), 1000);
        assert!(!awake.holding());
        awake.update(Some(0), 2000);
        assert!(!awake.holding());
        awake.update(Some(0), 1000 + RETRY_MS);
        assert!(awake.holding());
        assert_eq!((fake.started.get(), fake.live.get()), (2, 1));
    }
}
