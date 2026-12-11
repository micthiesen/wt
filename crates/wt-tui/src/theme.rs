//! The one palette every pane draws from. Nord-derived and deliberately
//! small, so panels feel coherent: a dark surface, three foreground weights,
//! and a handful of semantic hues. Status meaning lives in `badges`, never in
//! ad hoc colors at a call site.

use ratatui::style::{Color, Modifier, Style};

const fn rgb(hex: u32) -> Color {
    Color::Rgb((hex >> 16) as u8, (hex >> 8) as u8, hex as u8)
}

pub(crate) const BG: Color = rgb(0x1b1d23);
/// Title bar, footer, and modal surfaces sit one step above the board.
pub(crate) const BG_ALT: Color = rgb(0x23262e);
pub(crate) const SELECTED_BG: Color = rgb(0x3b4252);
/// A row the open cleanup menu will remove: the one fill on the board that
/// is not the cursor, so candidates stand out even beside a modal.
pub(crate) const CLEAN_BG: Color = rgb(0x35523f);
pub(crate) const BORDER: Color = rgb(0x3b4252);
/// Section rules: present but quieter than pane borders.
pub(crate) const BORDER_DIM: Color = rgb(0x2e3440);
pub(crate) const FG: Color = rgb(0xd8dee9);
pub(crate) const FG_DIM: Color = rgb(0x747b8a);
/// Body text that recedes below a colored header without dropping to
/// metadata gray (the work-status note is the tenant).
pub(crate) const FG_MID: Color = rgb(0xa6acb9);
pub(crate) const FG_BRIGHT: Color = rgb(0xeceff4);
/// Worktree IDs (`B4`), drawn bold (see [`id`]). Bold already lifts an
/// ID above body text in Ghostty, so its colour sits a little under body
/// text: at body colour or brighter it outshouts the selected title.
/// Neutral on purpose: hue belongs to status glyphs and badges.
pub(crate) const ID: Color = rgb(0xbfc5d1);
pub(crate) const ACCENT: Color = rgb(0x88c0d0);
pub(crate) const ACCENT_ALT: Color = rgb(0x81a1c1);
/// "Working, but backgrounded": same cool family as accent, quieter.
pub(crate) const TEAL: Color = rgb(0x6a9b8e);
pub(crate) const OK: Color = rgb(0xa3be8c);
pub(crate) const WARN: Color = rgb(0xebcb8b);
pub(crate) const ERR: Color = rgb(0xbf616a);
/// Usage percentages, in the 256-color steel, peach and coral that Claude
/// Code's status line uses, so the two read alike side by side.
pub(crate) const USAGE_LOW: Color = Color::Indexed(75);
pub(crate) const USAGE_MID: Color = Color::Indexed(215);
pub(crate) const USAGE_HIGH: Color = Color::Indexed(203);
pub(crate) const INFO: Color = rgb(0xb48ead);
pub(crate) const REMOTE: Color = rgb(0xe9967a);
pub(crate) const CLAUDE: Color = rgb(0xc47b3a);
pub(crate) const CODEX: Color = rgb(0x4d56d6);
/// Amber, the indigo complement, so Codex `working` contrasts in hue.
pub(crate) const CODEX_ALT: Color = rgb(0xe0a94f);
pub(crate) const OPENCODE: Color = rgb(0xa78bfa);
pub(crate) const PI: Color = rgb(0x58c4b8);
pub(crate) const PI_ALT: Color = rgb(0xf0a4c2);
/// Lime, the violet complement, so OpenCode `working` reads as its own hue.
pub(crate) const OPENCODE_ALT: Color = rgb(0x9ccf6e);

// Agent session states. Each is its family's hue (blue compacts, purple needs
// you, teal will wake by itself, yellow stopped, a muted mauve-grey for not
// known, dim not running) tuned so every pair, with each harness's working and finished
// colours, is at least 25 apart (CIE76 on BG), and the not-known one is as
// far from body and dim text: one glyph's colour must name its state, and an
// unknown glyph must not read as plain text.
pub(crate) const SESSION_COMPACTING: Color = rgb(0x5b8fd6);
pub(crate) const SESSION_NEEDS: Color = rgb(0xa46aad);
pub(crate) const SESSION_PENDING: Color = rgb(0x42835e);
pub(crate) const SESSION_ERRORED: Color = rgb(0xd3b38b);
pub(crate) const SESSION_UNKNOWN: Color = rgb(0x784860);
pub(crate) const SESSION_EXITED: Color = rgb(0x586f72);

pub(crate) fn fg(color: Color) -> Style {
    Style::new().fg(color)
}

pub(crate) fn dim() -> Style {
    fg(FG_DIM)
}

pub(crate) fn bold(color: Color) -> Style {
    Style::new().fg(color).add_modifier(Modifier::BOLD)
}

/// A worktree ID drawn over `base`, keeping its background. A line that is
/// dimmed on purpose (being removed, seen, kept by cleanup) passes its dim
/// style to the ID instead.
pub(crate) fn id(base: Style) -> Style {
    base.fg(ID).add_modifier(Modifier::BOLD)
}

/// Connector color for a stack lane. Lane 0 (the spine, and every linear
/// stack) stays dim; forked sibling lanes take distinct hues that avoid the
/// ok/err status colors so a rail tint never reads as a state.
pub(crate) fn lane_color(lane: u8) -> Color {
    const PALETTE: [Color; 4] = [INFO, TEAL, ACCENT_ALT, WARN];
    if lane == 0 {
        FG_DIM
    } else {
        PALETTE[usize::from(lane - 1) % PALETTE.len()]
    }
}
