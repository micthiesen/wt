//! Nerd Font icons used across the TUI. Requires a Nerd-Font-patched terminal
//! font. Every private-use codepoint lives here so call sites use readable
//! names. Codepoint reference: <https://www.nerdfonts.com/cheat-sheet>.
//!
//! Width contract: Unicode width tables measure these codepoints as one cell,
//! while many patched fonts draw them into two. Every glyph slot therefore
//! reserves two cells (glyph plus a space), and glyph-then-text pairs use two
//! spaces, so the right half of an icon never overlaps the next character.
//! Ghostty draws an icon two cells wide only when the cell after it holds a
//! plain space (or nothing) and the cell before it is not another icon; a
//! letter, a no-break space or a figure space after it shrinks it to one
//! cell. So the cell after a glyph is always a plain space, the ID in a
//! worktree's prefix included (`badges::prefix`).

// Row status markers.
pub const ROCKET: &str = "\u{F427}"; // busy, non-destructive op
pub const HOURGLASS: &str = "\u{F252}"; // initializing: creating or installing
pub const TRASH: &str = "\u{F48E}"; // busy, destructive (remove)
pub const UNLINK: &str = "\u{F529}"; // worktree path vanished
pub const SLASH: &str = "\u{F468}"; // circle-slash: gone / dropped / gated
pub const MERGE: &str = "\u{F419}"; // landed on the configured base
pub const PRODUCTION: &str = "\u{F417}"; // landed on the production branch
pub const PENCIL: &str = "\u{F448}"; // uncommitted changes
pub const CLEAN: &str = "\u{F06C}"; // leaf: clean working tree
pub const DOT: &str = "\u{F111}"; // asserted work state
pub const DOT_OUTLINE: &str = "\u{F10C}"; // todo / unasserted / stale
// Review stamp: the circle's own icon set, so the star fills the same box.
// `wt_core::STAMP_CURRENT` (U+2726) is for plain-text output; terminal fonts
// that lack it draw it from a fallback at a fraction of a circle's size.
pub const STAR: &str = "\u{F005}"; // stamped at the current head
pub const STAR_OUTLINE: &str = "\u{F006}"; // stamped, head moved since
pub const DOT_CIRCLE: &str = "\u{F192}"; // tracker: in progress
pub const HALF_CIRCLE: &str = "\u{F042}"; // tracker: review
pub const TASK_COMPLETE: &str = "\u{F058}";
pub const TASK_CANCELLED: &str = "\u{F057}";

// Pull requests.
pub const PR_OPEN: &str = "\u{F407}";
pub const PR_DRAFT: &str = "\u{F4DD}";
pub const PR_MERGED: &str = "\u{F4C9}";
pub const PR_CLOSED: &str = "\u{F4DC}";
// nf-md-baby_carriage: the row's marker while its agent holds the merge
// (`wt babysit`). One cell, as the other marker glyphs.
pub const BABY: &str = "\u{F068F}";

// CI checks.
pub const CHECK_PASS: &str = "\u{F49E}";
pub const CHECK_FAIL: &str = "\u{F52F}";
pub const CHECK_PENDING: &str = "\u{F43A}";

// Human review: approved, suggestions, and waiting (pending or unrequested,
// told apart by color). The eye keeps review-pending off the CI clock.
pub const THUMBS_UP: &str = "\u{F164}";
pub const LIGHTBULB: &str = "\u{F0EB}";
pub const EYE: &str = "\u{F441}";

// Review bot. Color carries state; the carrot is CodeRabbit's, everything
// else gets the checklist. Never a robot: Claude's session glyph owns that.
pub const CARROT: &str = "\u{EF3B}";
pub const REVIEW_CHECKLIST: &str = "\u{F45E}";

// Rebase lifecycle: a red warning triangle for a conflict (distinct from the
// failed-check circle) and one sync glyph whose color carries the stage.
pub const CONFLICT: &str = "\u{F421}";
pub const RESTACK: &str = "\u{F46A}";

pub const MERGE_QUEUE: &str = "\u{F4DB}";
pub const BOOK: &str = "\u{F405}"; // change guide
pub const BOLT: &str = "\u{F0E7}"; // dev server running
pub const BAN: &str = "\u{F05E}"; // environment not running
pub const COMMENT: &str = "\u{F41F}"; // headless action running
pub const REMOTE: &str = "\u{F233}"; // server: another repository's row
pub const WATCH: &str = "\u{F0F3}"; // bell: wt will act when something holds

// Harnesses.
pub const CLAUDE: &str = "\u{F06A9}";
pub const OPENCODE: &str = "\u{F018D}";

// History timeline (`H`): facts the board has no slot for.
pub const BRANCH: &str = "\u{F418}"; // worktree created
pub const AUTOMATION: &str = "\u{F085}"; // cogs: an automation rule fired
pub const SEND: &str = "\u{F1D8}"; // paper plane: a message to the agent
pub const SKILL: &str = "\u{F120}"; // terminal prompt: a skill or slash command ran
pub const NOTE: &str = "\u{F249}"; // sticky note: a mark someone added

// Feed lines that no board fact covers.
// Octicons, like the list's right group: Font Awesome's lettered circles
// draw their letters too small to read at cell size.
pub const SECTION: &str = "\u{F413}"; // folder: moved to a section
pub const BACK: &str = "\u{F455}"; // calendar: the day a row was set aside until
// A status line says what the status asks of the reader, not the row's dot.
pub const HAND: &str = "\u{F256}"; // raised hand: needs you
// In a session's slot while it waits on the person.
pub const ASK_QUESTION: &str = "\u{F420}"; // question circle: a question to answer
pub const ASK_APPROVAL: &str = "\u{F456}"; // lock: a permission or plan to approve
pub const BEAKER: &str = "\u{F499}"; // needs testing
pub const WRENCH: &str = "\u{F0AD}"; // working
pub const QUEUED: &str = "\u{F41B}"; // issue-opened circle: todo
pub const VERIFIED: &str = "\u{F4A1}"; // badge with a check: verified
pub const PR_COMMENT: &str = "\u{F442}"; // speech bubbles: someone commented
pub const NOTICE_WARN: &str = "\u{F421}"; // alert triangle: something degraded
pub const NOTICE_INFO: &str = "\u{F449}"; // info: anything else
pub const RISK_LOW: &str = "\u{F510}"; // shield with a check
pub const RISK_MEDIUM: &str = "\u{F49C}"; // plain shield
pub const RISK_HIGH: &str = "\u{F513}"; // shield with a cross
pub const PLUG: &str = "\u{F492}"; // an MCP server's event delivery
pub const KEY: &str = "\u{F43D}"; // a credential refused, or working again
pub const SKIP: &str = "\u{F517}"; // an action that had nothing to do
pub const MANAGER: &str = "\u{F4FD}"; // people: the manager session
pub const GEAR: &str = "\u{F423}"; // configuration

// What a row owes and its status banner, in the details pane and the
// history record. Nerd Font shapes followed by a plain space, so they draw
// the size of every other glyph.
pub const OWED_DUE: &str = DOT;
pub const OWED_WAITING: &str = DOT_OUTLINE;
pub const OWED_UNKNOWN: &str = "\u{F420}"; // question: a condition wt cannot read
pub const OWED_GATE: &str = SLASH; // the merge gate
pub const OWED_CLOCK: &str = "\u{F43A}"; // a landed row with nothing due yet
pub const OWED_DONE: &str = "\u{F42E}"; // check: a landed row that owes nothing

/// Pause marker for automation state. Font Awesome's, as the dots are: the
/// plain U+23F8 is missing from common terminal fonts, and a fallback to a
/// colour emoji font ignores the chip's colours.
pub const PAUSE: &str = "\u{F04C}";

pub fn harness_glyph(harness: &str) -> &'static str {
    match harness.to_ascii_lowercase().as_str() {
        "opencode" => OPENCODE,
        _ => CLAUDE,
    }
}
