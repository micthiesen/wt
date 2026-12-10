//! Nerd Font icons used across the TUI. Requires a Nerd-Font-patched terminal
//! font. Every private-use codepoint lives here so call sites use readable
//! names. Codepoint reference: <https://www.nerdfonts.com/cheat-sheet>.
//!
//! Width contract: Unicode width tables measure these codepoints as one cell,
//! while many patched fonts draw them into two. Every glyph slot therefore
//! reserves two cells (glyph plus a space), and glyph-then-text pairs use two
//! spaces, so the right half of an icon never overlaps the next character.
//! The one exception is a worktree's prefix (`badges::prefix`), where the ID
//! touches the glyph by design: terminals that widen icons (Ghostty) draw an
//! icon with no space after it in one cell, so it does not overlap the ID.
//! Where a prefix has no ID, a no-break space follows the glyph, which
//! Ghostty does not widen into, so the marker stays one cell there too.

// Row status markers.
pub(crate) const ROCKET: &str = "\u{F427}"; // busy, non-destructive op
pub(crate) const HOURGLASS: &str = "\u{F252}"; // initializing: creating or installing
pub(crate) const TRASH: &str = "\u{F48E}"; // busy, destructive (remove)
pub(crate) const UNLINK: &str = "\u{F529}"; // worktree path vanished
pub(crate) const SLASH: &str = "\u{F468}"; // circle-slash: gone / dropped / gated
pub(crate) const MERGE: &str = "\u{F419}"; // landed on the configured base
pub(crate) const PRODUCTION: &str = "\u{F417}"; // landed on the production branch
pub(crate) const PENCIL: &str = "\u{F448}"; // uncommitted changes
pub(crate) const CLEAN: &str = "\u{F06C}"; // leaf: clean working tree
pub(crate) const DOT: &str = "\u{F111}"; // asserted work state
pub(crate) const DOT_OUTLINE: &str = "\u{F10C}"; // todo / unasserted / stale
// Review stamp: the circle's own icon set, so the star fills the same box.
// `wt_core::STAMP_CURRENT` (U+2726) is for plain-text output; terminal fonts
// that lack it draw it from a fallback at a fraction of a circle's size.
pub(crate) const STAR: &str = "\u{F005}"; // stamped at the current head
pub(crate) const STAR_OUTLINE: &str = "\u{F006}"; // stamped, head moved since
pub(crate) const DOT_CIRCLE: &str = "\u{F192}"; // tracker: in progress
pub(crate) const HALF_CIRCLE: &str = "\u{F042}"; // tracker: review
pub(crate) const TASK_COMPLETE: &str = "\u{F058}";
pub(crate) const TASK_CANCELLED: &str = "\u{F057}";

// Pull requests.
pub(crate) const PR_OPEN: &str = "\u{F407}";
pub(crate) const PR_DRAFT: &str = "\u{F4DD}";
pub(crate) const PR_MERGED: &str = "\u{F4C9}";
pub(crate) const PR_CLOSED: &str = "\u{F4DC}";
// nf-md-baby_carriage: the row's marker while its agent holds the merge
// (`wt babysit`). One cell, as the other marker glyphs.
pub(crate) const BABY: &str = "\u{F068F}";

// CI checks.
pub(crate) const CHECK_PASS: &str = "\u{F49E}";
pub(crate) const CHECK_FAIL: &str = "\u{F52F}";
pub(crate) const CHECK_PENDING: &str = "\u{F43A}";

// Human review: approved, suggestions, and waiting (pending or unrequested,
// told apart by color). The eye keeps review-pending off the CI clock.
pub(crate) const THUMBS_UP: &str = "\u{F164}";
pub(crate) const LIGHTBULB: &str = "\u{F0EB}";
pub(crate) const EYE: &str = "\u{F441}";

// Review bot. Color carries state; the carrot is CodeRabbit's, everything
// else gets the checklist. Never a robot: Claude's session glyph owns that.
pub(crate) const CARROT: &str = "\u{EF3B}";
pub(crate) const REVIEW_CHECKLIST: &str = "\u{F45E}";

// Rebase lifecycle: a red warning triangle for a conflict (distinct from the
// failed-check circle) and one sync glyph whose color carries the stage.
pub(crate) const CONFLICT: &str = "\u{F421}";
pub(crate) const RESTACK: &str = "\u{F46A}";

pub(crate) const MERGE_QUEUE: &str = "\u{F4DB}";
pub(crate) const BOOK: &str = "\u{F405}"; // change guide
pub(crate) const BOLT: &str = "\u{F0E7}"; // dev server running
pub(crate) const BAN: &str = "\u{F05E}"; // environment not running
pub(crate) const COMMENT: &str = "\u{F41F}"; // headless action running
pub(crate) const REMOTE: &str = "\u{F233}"; // server: SSH host
pub(crate) const WATCH: &str = "\u{F0F3}"; // bell: wt will act when something holds

// Harnesses.
pub(crate) const CLAUDE: &str = "\u{F06A9}";
pub(crate) const CODEX: &str = "\u{F4AC}";
pub(crate) const OPENCODE: &str = "\u{F018D}";
pub(crate) const PI: &str = "π";

// History timeline (`H`): facts the board has no slot for.
pub(crate) const BRANCH: &str = "\u{F418}"; // worktree created
pub(crate) const AUTOMATION: &str = "\u{F085}"; // cogs: an automation rule fired
pub(crate) const SEND: &str = "\u{F1D8}"; // paper plane: a message to the agent
pub(crate) const SKILL: &str = "\u{F120}"; // terminal prompt: a skill or slash command ran
pub(crate) const NOTE: &str = "\u{F249}"; // sticky note: a mark someone added

// Feed lines (the attention and activity panes) that no board fact covers.
// Octicons, like the list's right group: Font Awesome's lettered circles
// draw their letters too small to read at cell size.
pub(crate) const SECTION: &str = "\u{F413}"; // folder: moved to a section
pub(crate) const PR_COMMENT: &str = "\u{F442}"; // speech bubbles: someone commented
pub(crate) const NOTICE_WARN: &str = "\u{F421}"; // alert triangle: something degraded
pub(crate) const NOTICE_INFO: &str = "\u{F449}"; // info: anything else
pub(crate) const RISK_LOW: &str = "\u{F510}"; // shield with a check
pub(crate) const RISK_MEDIUM: &str = "\u{F49C}"; // plain shield
pub(crate) const RISK_HIGH: &str = "\u{F513}"; // shield with a cross
pub(crate) const PLUG: &str = "\u{F492}"; // an MCP server's event delivery
pub(crate) const KEY: &str = "\u{F43D}"; // a credential refused, or working again
pub(crate) const SKIP: &str = "\u{F517}"; // an action that had nothing to do
pub(crate) const MANAGER: &str = "\u{F4FD}"; // people: the manager session
pub(crate) const GEAR: &str = "\u{F423}"; // configuration

// What a row owes, in the details pane. Base-font shapes: they center on
// the line like the note rail beneath them, unlike the Nerd Font dots.
pub(crate) const OWED_DUE: &str = "●";
pub(crate) const OWED_WAITING: &str = "○";
pub(crate) const OWED_UNKNOWN: &str = "?";
// Base font, unlike SLASH: one cell, so the text after it starts in the
// column the other marks' text does.
pub(crate) const OWED_GATE: &str = "⊘"; // the merge gate
pub(crate) const OWED_CLOCK: &str = "◷"; // a landed row with nothing due yet
pub(crate) const OWED_DONE: &str = "✓"; // a landed row that owes nothing

/// Pause marker for automation state. Font Awesome's, as the dots are: the
/// plain U+23F8 is missing from common terminal fonts, and a fallback to a
/// colour emoji font ignores the chip's colours.
pub(crate) const PAUSE: &str = "\u{F04C}";
