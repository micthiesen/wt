//! The in-app keymap is shared by rendering and bounded keyboard scrolling.
//!
//! Lines are grouped into sections. A heading is a line with no leading
//! space; an entry starts with two spaces, a key column, then its meaning;
//! a blank line separates sections. Search keeps the heading of every
//! section that has a matching entry.
//!
//! An entry may end with `// ` and words a person would search for that its
//! meaning does not say (`/cleanup` finds `c` and `d`). They are never drawn.

/// Choosing a new binding:
/// - a lowercase letter acts on the row under the cursor, its capital is the
///   same verb at a wider scope or that verb's palette (`d` / `D`, `w` /
///   `W`). Capitals that do not follow this (`F`, `P`, `R`, `U` and more)
///   are exceptions, not precedents;
/// - a frequent action gets one unshifted key, a rare one a place in a
///   palette (`a`, `;`, `M`);
/// - one key per action, no aliases. `F12` stays beside Enter because it
///   also leaves a session;
/// - the key that opens a layer also confirms or closes it;
/// - nothing destructive runs on one key without a confirmation;
/// - no action needs a chord only the kitty keyboard protocol can send.
pub(crate) const LINES: &[&str] = &[
    "Navigation",
    "  j / k, arrows      Move cursor",
    "  g / G, Home / End  First / last item",
    "  PgUp / PgDn        Move half a page",
    "  Space              Next open prompt, then next row needing you (status, checks, review, failed action)",
    "  Tab                Fold / unfold the section under the cursor",
    "  h / l              Fold the row's section / unfold a folded section // collapse expand tree",
    "  Ctrl+D / Ctrl+U    Next section / start of this one, then previous",
    "  Ctrl+J / Ctrl+K    Scroll details",
    "  V                  Show or hide long notes in details in full; the decision the row waits on, over the board",
    "  /                  Jump to a row by ID, name, title or branch; arrows next / previous match // search find goto",
    "",
    "Decisions",
    "  1-9                Answer what the details pane asks: an agent's question, permission or plan, or its needs-human ask // approve allow deny choose yes no prompt",
    "  0                  Send the picks of a question that takes several // submit multi select",
    "  1 / 2 on an ask    Do what the agent recommends / answer in your own words",
    "  Esc                Start a half-given answer over",
    "",
    "Menus",
    "  j / k, g / G       Move in any picker, palette, confirmation or yank menu; PgUp / PgDn page",
    "  /                  Search a picker, palette, log or help; letters type into it // filter find narrow",
    "  Enter / Esc        Pick the match (help: run it; logs: keep the filter) / clear the search, again closes",
    "",
    "Worktree",
    "  o                  Open in editor // code vscode cursor zed",
    "  p                  Open PR // pull request github browser",
    "  i / I              Open issue / open the primary tracker issue",
    "  #                  Set the tracker id (empty clears)",
    "  s                  Open the dev server // browser url port localhost",
    "  z                  Open the change guide ([guides] enabled)",
    "  Z                  Open the verification provider's page for the row's pull request ([verification]) // checks owed release",
    "  y                  Copy picker: b d p n i I r, j/k, y/Enter, 1-9 // clipboard yank branch path url",
    "  y on folded        Copy section name (n), slugs (s), branches (b), list (l)",
    "  t                  Rename the worktree title // name retitle label",
    "  H                  History: how the row got here (H / Esc / q closes) // timeline log events",
    "  d                  Remove worktree (confirmation) // delete cleanup trash archive destroy close",
    "",
    "Pull request",
    "  a m                Toggle merge when ready // auto-merge automerge merge queue land",
    "  e                  Mark ready for review (confirmation)",
    "  E                  Ship: mark ready, arm merge // land publish",
    "  f                  Failed check logs // ci tests build errors output",
    "",
    "Sessions",
    "  a                  Action picker; stops a running action // run command menu kill cancel",
    "  a <letter>         Run an action by its letter",
    "  a u / a g          Agent: update work status / continue work",
    "  a d                Start or restart the dev server",
    "  a s                Stop the dev server",
    "  a l                Dev server logs (l closes) // output",
    "  a c                Custom prompt in a textarea: shift+enter / ctrl+j new line, esc twice drops a draft",
    "  ;                  Session palette: the row's harness and its state // agent claude opencode terminal",
    "  ; Enter / ; ;      Attach the harness's session, or start it",
    "  ; Tab              Switch the harness the row uses (F12 follows)",
    "  ; n / ; r          Fresh conversation / previous conversation",
    "  ; p                Full / normal permissions (Claude Code); restarts the session",
    "  ; d                Close the highlighted other session, else the row's",
    "  ; x                Kill the highlighted other session, else the row's",
    "  ; g / ; z / ; c    Continue work / open in editor / custom prompt",
    "  Shift+Tab          Cycle primary harness (rows with no harness used yet)",
    "  Enter / F12        Enter the row's agent session, or start it // attach claude opencode",
    "  Shift+F12          Start an agent session with a chosen harness",
    "  F10                Enter the shell session // terminal attach",
    "  Shift+F10          Stop the shell session (confirmation) // terminal kill",
    "  F11                Enter the diff session",
    "  Shift+F11          Stop the diff session (confirmation)",
    "  C                  Close idle agent sessions: s / C this section, a whole board // cleanup kill stop sessions",
    "",
    "Organize",
    "  v                  Move to section: j/k pick, / searches or names a new one, Enter or v moves // group folder file new create",
    "  L                  Rename current section // group",
    "  D                  Dissolve current section; its worktrees go to the Inbox // remove delete group",
    "  b                  Record fork base (picker); b b confirms; never rebases // parent stack branch",
    "  u                  Work status: t w r n h y v d, a/p ready + verify in staging/production, x clears, m note // state progress done",
    "  R                  Restack (rebase) the row or its stack; /restack on conflict // sync update stack",
    "  S                  Restack every stack no agent is working in: s this section, a whole board",
    "  J / K              Move row, stack, or folded section // reorder sort",
    "  w                  Set aside: the row and what is stacked on it, or a folded section's rows // hide park snooze defer backlog shelve",
    "  w w / w 1-9        until brought back / that many days; w t two weeks, w m a month // snooze remind until return date",
    "  W                  Later: the worktrees set aside and when each is back (w there brings one back now) // hidden parked snoozed deferred backlog shelf",
    "  F                  Notes for the row's agent, handed over with its next prompt: a adds, d d deletes // note inbox fyi memo tell remind message context",
    "",
    "Automations",
    "  Q                  Automations: routines, and running, queued and recent runs",
    "  Q c / Q r          Clear the queue / run, pause or resume a routine",
    "  A                  Pause / resume all automations",
    "  Ctrl+A             Pause / resume this row or its stack",
    "",
    "Manager",
    "  m                  Enter the manager session // fleet coordinator",
    "  M                  Manager palette; Enter / M M attaches or confirms the highlighted row",
    "  M d t o n a s      Digest, triage, merge order, nudge, audit, start next",
    "  M r / M m / M c    Ask about row / compact context / custom message",
    "  M N R D X P        Manager session: fresh, back, close, kill, permissions; Tab switches harness",
    "",
    "Global",
    "  n / N              New worktree in the Inbox / at the selected row, in a repository you choose when the board shows several // create add branch repo repository",
    "  c                  Clean landed worktrees // cleanup remove delete prune sweep merged",
    "  T                  Removed-worktree history (H there: a removed row's timeline) // restore undo deleted archive",
    "  r / Ctrl+R         Refresh / clear derived caches (confirmation) // reload update fetch",
    "  , / .              wt source session / dotfiles session",
    "  < / >              wt palette / dotfiles palette: Enter attach, n fresh, r back, d close, x kill, p permissions, Tab harness",
    "  < g / < m / < z    Slot palette: continue, compact, editor (c custom); > the same",
    "  O                  Open the main clone in the editor",
    "  P                  Performance overlay // cpu memory slow load processes",
    "  U                  What's new: release highlights and history // update changelog release notes version",
    "  :                  Run a wt command (doctor, ls) in the row's checkout; ↑ recalls // cli command line shell copy output",
    "  ?                  Help: / searches, Enter runs the entry under the cursor // commands run do palette",
    "  q / Ctrl+C         Quit // exit close",
    "",
    "Removed worktrees (T)",
    "  Enter              Restore the worktree // undo undelete",
    "  p / i              Open recorded PR / issue",
    "  Z                  Open the verification provider's page for its pull request",
    "  y                  Copy branch name",
    "  Ctrl+A             Pause / resume its automations",
    "  l                  Only rows with a loose end: work not landed, something owed, a task still open // filter",
    "  T / Esc            Back to worktrees",
    "",
    "Later (W)",
    "  w                  Bring the row and what is stacked on it back to the board // unhide restore",
    "  W / Esc            Back to worktrees",
    "",
    "Attention feed",
    "  x                  Mark the feed seen // logs output",
    "  Ctrl+E / Ctrl+Y    Scroll the feed down / up",
    "  Esc                Back to the newest lines",
    "",
    "Performance (P)",
    "  j / k              Scroll three lines (Ctrl+E / Ctrl+Y too)",
    "  PgUp / PgDn        Scroll half a page (Ctrl+D / Ctrl+U too)",
    "  g / G, Home / End  Top / bottom",
    "  i                  Send the snapshot to the wt session and enter it",
    "  c                  Toggle continuous sampling",
    "  r                  Sample now",
    "  P / Esc / q        Close",
    "",
    "Modals",
    "  key key            Re-press the opener to confirm (v v, ; ;, a a)",
    "  Enter              Confirm highlighted",
    "  j / k, arrows      Move",
    "  1-9                Pick by number where offered",
    "  y / n              Confirm / cancel a confirmation",
    "  Esc / q / Ctrl+C   Cancel",
    "",
    "Mouse",
    "  Wheel              Scroll the pane under the pointer",
    "  Click a link       Open it in the browser (p PR, i issue, z guide) // url hyperlink",
    "",
    "Selection",
    "  Mouse drag         Selects text; release copies it to the clipboard",
    "",
    "Sync notation",
    "  (↑N ↓M)            Ahead / behind vs the upstream (remote) branch",
    "  [↑N ↓M]            Ahead / behind vs the base branch",
    "",
    "New worktree name: flags",
    "  --base <ref>       Branch off <ref> instead of the configured base",
    "  --attach           Attach to an existing branch for the id",
    "  --any              With --attach, match any author's branch",
];

/// A line as drawn, and the search words kept beside it.
pub(crate) fn split_aliases(line: &str) -> (&str, &str) {
    line.split_once(" // ").unwrap_or((line, ""))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn entries_have_a_key_column_and_no_em_dashes() {
        assert!(LINES.iter().all(|line| !line.contains('\u{2014}')));
        // Every entry separates its key column from its meaning with two
        // spaces; the overlay splits on that gap.
        for line in LINES.iter().filter(|line| line.starts_with("  ")) {
            assert!(
                line.trim().split_once("  ").is_some(),
                "entry without a key column: {line:?}"
            );
        }
    }
}
