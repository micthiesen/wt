//! Compact, then close: whether wt asks a harness to compact a session's
//! conversation before it closes the session as idle, and how the host
//! waits for that compaction before closing.
//!
//! Claude Code caches a conversation's prompt for an hour. A request after
//! that re-sends the whole conversation as a cache write, at twice the input
//! price; a request within it reads the cache at a twentieth (Opus) or a
//! fortieth (Fable). Claude Code compacts a conversation left idle for about
//! 54 minutes, but only in a live process: a session closed before that is
//! resumed later in full. wt asks the harness to compact it first, while its
//! cache is still warm, and closes it once the compaction has finished. The
//! harness compacts; wt only types its own command and watches its hooks.

use crate::HarnessId;

/// The context size Claude Code idle-compacts from when nothing sets
/// `CLAUDE_CODE_IDLE_COMPACT_MIN_TOKENS`, which `CloseFacts::min_tokens`
/// carries. Compacting before a close uses the same threshold: compacting
/// a warm conversation of C tokens costs a cache read of 0.05 x C plus
/// about 4.5K output tokens, and the next request then writes about 48K +
/// 0.05 x C tokens instead of C, which pays off when the session is resumed
/// with probability above about 29% at 100K, 16% at 150K and 11% at 200K.
/// Of the idle sessions wt closed over five days, 72% were resumed.
pub const COMPACT_MIN_TOKENS: u64 = 200_000;

/// How old the conversation's last request may be for its cache to count as
/// warm. The cache lives an hour from the start of that request, while wt
/// measures from when its reply was written, a little later; that skew and
/// the compaction itself (a median of 36 seconds, a few minutes for the
/// largest) fit in the ten minutes left. A compaction of a cold cache re-sends the whole conversation at
/// full price, which costs more than the resume it would save.
pub const CACHE_WARM_MS: i64 = 50 * 60_000;

/// How long after its command the compaction must have started. wt's mod
/// runs a command within a second of taking it.
pub const COMPACT_START_MS: i64 = 60_000;

/// How long a compaction is waited for before wt stops waiting and leaves
/// the session open. Never a reason to end a session mid-compaction.
pub const COMPACT_WAIT_MS: i64 = 10 * 60_000;

/// How long after its compaction a session may still read as working (its
/// registry catching up) before wt takes that as a new turn.
pub const CLOSE_SETTLE_MS: i64 = 30_000;

/// Whether a close requested at `requested_ms` (the marker a pending
/// compact-then-close leaves on the session) still stands at `now_ms`. A
/// marker whose waiting process ended counts for nothing at once (the
/// owner it names, `wt_harness::close_marker`); this bound only stops a
/// waiter that hangs from holding the session out of `C` forever.
pub fn close_pending(requested_ms: i64, now_ms: i64) -> bool {
    now_ms.saturating_sub(requested_ms) < COMPACT_WAIT_MS + CLOSE_SETTLE_MS
}

/// What the host read of a session it is about to close as idle.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CloseFacts {
    /// `[harness] compact_before_close`.
    pub enabled: bool,
    pub harness: HarnessId,
    /// Launched with wt's hooks, which report a compaction's start and end.
    pub hooked: bool,
    /// Idle by the rule `C` closes on (`SessionState::close_kept`).
    pub idle: bool,
    /// Tokens in the conversation's context, from its last reply.
    pub context_tokens: Option<u64>,
    /// The context size Claude Code compacts an idle conversation from
    /// (`CLAUDE_CODE_IDLE_COMPACT_MIN_TOKENS`, default
    /// `COMPACT_MIN_TOKENS`): the smallest worth compacting before a close.
    pub min_tokens: u64,
    /// Something compacted the conversation after its last reply.
    pub compacted: bool,
    /// When the conversation's last reply was written, epoch ms.
    pub last_request_ms: Option<i64>,
    pub now_ms: i64,
}

impl CloseFacts {
    /// How old the cache is, when the last request is known.
    pub fn cache_age_ms(&self) -> Option<i64> {
        self.last_request_ms
            .map(|at| self.now_ms.saturating_sub(at).max(0))
    }
}

/// How a close goes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CloseMode {
    /// Ask the harness to compact, wait for it, then close.
    CompactFirst,
    /// Close now, for this reason.
    Plain(Plain),
}

/// Why a close does not compact first.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Plain {
    /// `[harness] compact_before_close` is off.
    Off,
    /// Only Claude Code is asked to compact.
    Harness,
    /// Without wt's hooks wt cannot tell when the compaction ends.
    NoHooks,
    /// Not idle: a close of a busy session is a stop, never delayed.
    NotIdle,
    /// Already compacted since its last reply: by the harness's own idle
    /// compaction, by a person, or by wt.
    Compacted,
    /// The context size is not known: an unknown size never compacts.
    ContextUnknown,
    /// Under `CloseFacts::min_tokens`, too small to pay for its compaction.
    Small { min_tokens: u64 },
    /// When the conversation last ran is not known.
    CacheAgeUnknown,
    /// The cache has expired, or will before a compaction could finish.
    CacheCold,
}

impl Plain {
    pub fn text(self) -> String {
        let text = match self {
            Self::Off => "compact_before_close is off",
            Self::Harness => "only Claude Code is compacted",
            Self::NoHooks => "launched without wt's hooks",
            Self::NotIdle => "not idle",
            Self::Compacted => "already compacted",
            Self::ContextUnknown => "context size not known",
            Self::Small { min_tokens } => {
                return format!("context under {}K tokens", min_tokens / 1000);
            }
            Self::CacheAgeUnknown => "last request time not known",
            Self::CacheCold => "prompt cache cold",
        };
        text.to_owned()
    }
}

/// Whether a close of an idle session compacts it first. Removal and
/// cleanup never ask: they end a session nothing will resume.
pub fn decide(facts: &CloseFacts) -> CloseMode {
    let plain = |why| CloseMode::Plain(why);
    if !facts.enabled {
        return plain(Plain::Off);
    }
    if facts.harness != HarnessId::Claude {
        return plain(Plain::Harness);
    }
    if !facts.hooked {
        return plain(Plain::NoHooks);
    }
    if !facts.idle {
        return plain(Plain::NotIdle);
    }
    if facts.compacted {
        return plain(Plain::Compacted);
    }
    let Some(tokens) = facts.context_tokens else {
        return plain(Plain::ContextUnknown);
    };
    if tokens < facts.min_tokens {
        return plain(Plain::Small {
            min_tokens: facts.min_tokens,
        });
    }
    match facts.cache_age_ms() {
        None => plain(Plain::CacheAgeUnknown),
        Some(age) if age >= CACHE_WARM_MS => plain(Plain::CacheCold),
        Some(_) => CloseMode::CompactFirst,
    }
}

/// How old an idle conversation's last request must be before wt asks for
/// its compaction (`[harness] compact_idle`). Claude Code compacts an idle
/// conversation itself about 54 minutes after that request, but not every
/// one: of 40 idle sessions over the threshold that wt closed in six days,
/// 12 had not been compacted when their cache expired, and a session that
/// was resumed is not compacted until it runs again. wt asks first, late
/// enough that a person who stepped away is unlikely to come back to a
/// summary, and early enough to finish inside `CACHE_WARM_MS`.
pub const IDLE_COMPACT_AFTER_MS: i64 = 40 * 60_000;

/// Whether wt asks an idle session to compact now.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum IdleCompact {
    Ask,
    /// Worth compacting, once its last request is `IDLE_COMPACT_AFTER_MS`
    /// old.
    Early,
    /// Not until it runs again, and why.
    No(Plain),
}

/// `decide`'s rule for a session that stays open: the same conversations
/// are worth compacting, from `IDLE_COMPACT_AFTER_MS` after the last
/// request until the cache is no longer warm.
pub fn idle_compact(facts: &CloseFacts) -> IdleCompact {
    match decide(facts) {
        CloseMode::Plain(why) => IdleCompact::No(why),
        CloseMode::CompactFirst
            if facts
                .cache_age_ms()
                .is_some_and(|age| age >= IDLE_COMPACT_AFTER_MS) =>
        {
            IdleCompact::Ask
        }
        CloseMode::CompactFirst => IdleCompact::Early,
    }
}

/// How long after a conversation's last request Claude Code may still
/// compact it while idle: it does so about 54 minutes after that request,
/// before the hour-long prompt cache expires.
pub const IDLE_COMPACT_MS: i64 = 60 * 60_000;

/// Whether a restart onto an update (`restart_idle_on_update`) waits
/// because the harness may still compact the session while idle: a
/// conversation of at least `CloseFacts::min_tokens`, not compacted since its
/// last reply, which is under `IDLE_COMPACT_MS` old. Measured on Claude
/// Code 2.1.345 with two sessions of about 155K tokens: the one left alone
/// was compacted 54 minutes after its last request; the one ended after 5.5
/// minutes idle and resumed on the same conversation (what a restart does)
/// was never compacted, neither 54 minutes after that request nor after the
/// restart, so its next message after the hour re-sent everything. An
/// unknown size or reply time restarts as before.
pub fn awaits_idle_compaction(facts: &CloseFacts) -> bool {
    facts.harness == HarnessId::Claude
        && !facts.compacted
        && facts
            .context_tokens
            .is_some_and(|tokens| tokens >= facts.min_tokens)
        && facts
            .cache_age_ms()
            .is_some_and(|age| age < IDLE_COMPACT_MS)
}

/// What the host sees of a session it waits on.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Seen {
    /// It ended.
    Gone,
    /// It is no longer simply idle on the conversation wt asked to
    /// compact: replaced, attached, another conversation.
    Changed(String),
    /// Its state could not be read this time.
    Unknown,
    /// Compacting now.
    Compacting,
    /// A compaction finished since the request; `settled` once the
    /// harness reports no work in progress.
    Compacted { settled: bool },
    /// Neither compacting nor compacted since the request.
    Waiting,
    /// As `Waiting`, and it has answered that it will not compact, and why.
    Refused(String),
}

/// What the host does next.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Step {
    Wait,
    /// Run the ordinary idle close, which checks everything again.
    Close,
    /// It will not compact, for this reason: run the ordinary idle close
    /// without that.
    CloseUncompacted(String),
    /// It ended on its own; nothing to do.
    Gone,
    /// Leave it open, for this reason.
    Cancel(String),
    /// The compaction did not finish in time: stop waiting, leave it open.
    GiveUp,
}

/// One pending compact-then-close, as its host waits on it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PendingClose {
    pub requested_ms: i64,
    started: bool,
    compacted_ms: Option<i64>,
}

impl PendingClose {
    pub fn new(requested_ms: i64) -> Self {
        Self {
            requested_ms,
            started: false,
            compacted_ms: None,
        }
    }

    pub fn step(&mut self, seen: Seen, now_ms: i64) -> Step {
        let waited = now_ms.saturating_sub(self.requested_ms);
        match seen {
            Seen::Gone => Step::Gone,
            Seen::Changed(why) => Step::Cancel(why),
            Seen::Compacted { settled: true } => Step::Close,
            Seen::Compacted { settled: false } => {
                let since = *self.compacted_ms.get_or_insert(now_ms);
                if now_ms.saturating_sub(since) >= CLOSE_SETTLE_MS {
                    Step::Cancel("it started working again after its compaction".into())
                } else {
                    Step::Wait
                }
            }
            Seen::Compacting => {
                self.started = true;
                if waited >= COMPACT_WAIT_MS {
                    Step::GiveUp
                } else {
                    Step::Wait
                }
            }
            Seen::Waiting | Seen::Refused(_) if self.started => {
                Step::Cancel("its compaction ended without finishing".into())
            }
            Seen::Waiting if waited >= COMPACT_START_MS => {
                Step::Cancel("its compaction did not start".into())
            }
            Seen::Waiting => Step::Wait,
            Seen::Refused(why) => Step::CloseUncompacted(why),
            Seen::Unknown if waited >= COMPACT_WAIT_MS => Step::GiveUp,
            Seen::Unknown => Step::Wait,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const NOW: i64 = 1_800_000_000_000;
    const MINUTE: i64 = 60_000;

    fn warm() -> CloseFacts {
        CloseFacts {
            enabled: true,
            harness: HarnessId::Claude,
            hooked: true,
            idle: true,
            context_tokens: Some(160_000),
            min_tokens: 150_000,
            compacted: false,
            last_request_ms: Some(NOW - 10 * MINUTE),
            now_ms: NOW,
        }
    }

    #[test]
    fn only_a_warm_large_idle_hooked_claude_conversation_compacts_first() {
        assert_eq!(decide(&warm()), CloseMode::CompactFirst);
        let plain = |change: fn(&mut CloseFacts)| {
            let mut facts = warm();
            change(&mut facts);
            match decide(&facts) {
                CloseMode::Plain(why) => why,
                CloseMode::CompactFirst => panic!("{facts:?} compacts"),
            }
        };
        assert_eq!(plain(|facts| facts.enabled = false), Plain::Off);
        assert_eq!(
            plain(|facts| facts.harness = HarnessId::Opencode),
            Plain::Harness
        );
        assert_eq!(plain(|facts| facts.hooked = false), Plain::NoHooks);
        assert_eq!(plain(|facts| facts.idle = false), Plain::NotIdle);
        assert_eq!(plain(|facts| facts.compacted = true), Plain::Compacted);
        assert_eq!(
            plain(|facts| facts.context_tokens = None),
            Plain::ContextUnknown
        );
        assert_eq!(
            plain(|facts| facts.context_tokens = Some(149_999)),
            Plain::Small {
                min_tokens: 150_000
            }
        );
        assert_eq!(
            Plain::Small {
                min_tokens: 150_000
            }
            .text(),
            "context under 150K tokens"
        );
        assert_eq!(
            plain(|facts| facts.last_request_ms = None),
            Plain::CacheAgeUnknown
        );
        assert_eq!(
            plain(|facts| facts.last_request_ms = Some(NOW - CACHE_WARM_MS)),
            Plain::CacheCold
        );
        // The boundaries: exactly the minimum compacts, a minute short of
        // cold compacts, and a clock that reads the reply as later than now
        // counts as warm.
        let mut edge = warm();
        edge.context_tokens = Some(150_000);
        edge.last_request_ms = Some(NOW - CACHE_WARM_MS + MINUTE);
        assert_eq!(decide(&edge), CloseMode::CompactFirst);
        edge.last_request_ms = Some(NOW + MINUTE);
        assert_eq!(edge.cache_age_ms(), Some(0));
        assert_eq!(decide(&edge), CloseMode::CompactFirst);
    }

    /// An open idle session is asked to compact between forty minutes after
    /// its last request and the end of its warm cache, by `decide`'s rule.
    #[test]
    fn an_idle_session_is_asked_to_compact_only_late_in_its_warm_cache() {
        let at = |age_minutes: i64| {
            let mut facts = warm();
            facts.last_request_ms = Some(NOW - age_minutes * MINUTE);
            idle_compact(&facts)
        };
        assert_eq!(at(39), IdleCompact::Early);
        assert_eq!(at(40), IdleCompact::Ask);
        assert_eq!(at(49), IdleCompact::Ask);
        assert_eq!(at(50), IdleCompact::No(Plain::CacheCold));
        let mut compacted = warm();
        compacted.last_request_ms = Some(NOW - 45 * MINUTE);
        compacted.compacted = true;
        assert_eq!(idle_compact(&compacted), IdleCompact::No(Plain::Compacted));
    }

    /// A restart waits while the harness may still compact the session
    /// itself; anything unknown, small, compacted or past the hour restarts.
    #[test]
    fn a_restart_waits_only_for_an_idle_compaction_still_to_come() {
        assert!(awaits_idle_compaction(&warm()));
        let waits = |change: fn(&mut CloseFacts)| {
            let mut facts = warm();
            change(&mut facts);
            awaits_idle_compaction(&facts)
        };
        // Neither the setting, the hooks nor a cold cache for wt's own
        // compaction matter: only whether the harness will compact it.
        assert!(waits(|facts| facts.enabled = false));
        assert!(waits(|facts| facts.hooked = false));
        assert!(waits(
            |facts| facts.last_request_ms = Some(NOW - 55 * MINUTE)
        ));
        assert!(waits(|facts| facts.context_tokens = Some(150_000)));
        assert!(!waits(
            |facts| facts.last_request_ms = Some(NOW - 60 * MINUTE)
        ));
        assert!(!waits(|facts| facts.last_request_ms = None));
        assert!(!waits(|facts| facts.context_tokens = None));
        assert!(!waits(|facts| facts.context_tokens = Some(149_999)));
        assert!(!waits(|facts| facts.compacted = true));
        assert!(!waits(|facts| facts.harness = HarnessId::Opencode));
    }

    #[test]
    fn a_pending_close_waits_for_the_compaction_then_closes() {
        let mut pending = PendingClose::new(NOW);
        assert_eq!(pending.step(Seen::Waiting, NOW + 1_000), Step::Wait);
        assert_eq!(pending.step(Seen::Compacting, NOW + 2_000), Step::Wait);
        assert_eq!(pending.step(Seen::Unknown, NOW + 3_000), Step::Wait);
        // The registry catches up a moment after the compaction ends.
        assert_eq!(
            pending.step(Seen::Compacted { settled: false }, NOW + 40_000),
            Step::Wait
        );
        assert_eq!(
            pending.step(Seen::Compacted { settled: true }, NOW + 41_000),
            Step::Close
        );
    }

    #[test]
    fn anything_but_a_compaction_cancels_or_gives_up() {
        let started = || {
            let mut pending = PendingClose::new(NOW);
            assert_eq!(pending.step(Seen::Compacting, NOW + 1_000), Step::Wait);
            pending
        };
        assert_eq!(started().step(Seen::Gone, NOW + 2_000), Step::Gone);
        assert_eq!(
            started().step(Seen::Changed("a terminal is attached".into()), NOW + 2_000),
            Step::Cancel("a terminal is attached".into())
        );
        // It stopped compacting without finishing: a failed compaction.
        assert_eq!(
            started().step(Seen::Waiting, NOW + 2_000),
            Step::Cancel("its compaction ended without finishing".into())
        );
        // Stopped once it ran, which its mod reports as not taken.
        assert_eq!(
            started().step(Seen::Refused("stopped".into()), NOW + 2_000),
            Step::Cancel("its compaction ended without finishing".into())
        );
        // It will never start: nothing to wait for, and no reason to stay.
        assert_eq!(
            PendingClose::new(NOW).step(Seen::Refused("no /compact".into()), NOW + 1_000),
            Step::CloseUncompacted("no /compact".into())
        );
        // Never started.
        let mut idle = PendingClose::new(NOW);
        assert_eq!(
            idle.step(Seen::Waiting, NOW + COMPACT_START_MS - 1),
            Step::Wait
        );
        assert_eq!(
            idle.step(Seen::Waiting, NOW + COMPACT_START_MS),
            Step::Cancel("its compaction did not start".into())
        );
        // Still compacting, or unreadable, at the bound: stop waiting.
        assert_eq!(
            started().step(Seen::Compacting, NOW + COMPACT_WAIT_MS),
            Step::GiveUp
        );
        assert_eq!(
            started().step(Seen::Unknown, NOW + COMPACT_WAIT_MS),
            Step::GiveUp
        );
        // Busy too long after it compacted: a new turn.
        let mut busy = started();
        assert_eq!(
            busy.step(Seen::Compacted { settled: false }, NOW + 5_000),
            Step::Wait
        );
        assert_eq!(
            busy.step(
                Seen::Compacted { settled: false },
                NOW + 5_000 + CLOSE_SETTLE_MS
            ),
            Step::Cancel("it started working again after its compaction".into())
        );
    }

    #[test]
    fn a_close_marker_expires_once_nothing_can_be_waiting_on_it() {
        assert!(close_pending(NOW, NOW));
        assert!(close_pending(NOW, NOW + COMPACT_WAIT_MS));
        assert!(!close_pending(NOW, NOW + COMPACT_WAIT_MS + CLOSE_SETTLE_MS));
    }
}
