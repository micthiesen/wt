//! The in-app keymap is shared by rendering and bounded keyboard scrolling.
//!
//! Lines are grouped into sections. A heading is a line with no leading
//! space; an entry starts with two spaces, a key column, then its meaning;
//! a blank line separates sections. Search keeps the heading of every
//! section that has a matching entry.
//!
//! An entry may end with `// ` and words a person would search for that its
//! meaning does not say (`/cleanup` finds `c` and `d`). They are never drawn.
pub(crate) const LINES: &[&str] = &[
    "Navigation",
    "  j / k, arrows      Move cursor",
    "  g / G, Home / End  First / last item",
    "  PgUp / PgDn        Move half a page",
    "  Space              Next row needing you (status, checks, review, failed action)",
    "  Tab                Fold / unfold the section under the cursor",
    "  Ctrl+D / Ctrl+U    Next section / start of this one, then previous",
    "  Ctrl+J / Ctrl+K    Scroll details",
    "  V                  Show or hide long notes in details in full",
    "",
    "Menus",
    "  j / k, g / G       Move in any picker, palette, confirmation or yank menu; PgUp / PgDn page",
    "  /                  Search a picker, palette, log or help; letters type into it // filter find narrow",
    "  Enter / Esc        Pick the match (help, logs: keep the filter) / clear the search, again closes",
    "",
    "Worktree",
    "  o                  Open in editor // code vscode cursor zed",
    "  p                  Open PR // pull request github browser",
    "  i / I              Open issue / primary tracker issue",
    "  #                  Set the tracker id (empty clears)",
    "  s                  Open the dev server // browser url port localhost",
    "  z                  Open the change guide ([guides] enabled)",
    "  y                  Copy picker: b d p n i I r, j/k, y/Enter, 1-9 // clipboard yank branch path url",
    "  y on folded        Copy section name (n), slugs (s), branches (b), list (l)",
    "  t                  Rename the worktree title // name retitle label",
    "  H                  History: how the row got here (H / Esc / q closes) // timeline log events",
    "  d                  Remove worktree (confirmation) // delete cleanup trash archive destroy close",
    "",
    "Pull request",
    "  ! m                Toggle merge when ready // auto-merge automerge merge queue land",
    "  e                  Mark ready for review (confirmation)",
    "  E                  Ship: mark ready, arm merge // land publish",
    "  f                  Failed check logs // ci tests build errors output",
    "  v                  Choose reviewers; Space toggles, v / Enter submits // review request",
    "",
    "Sessions",
    "  !                  Action picker; stops a running action // run command menu kill cancel",
    "  ! <letter>         Run an action by its letter",
    "  ! u / ! g          Agent: update work status / continue work",
    "  ! d / ! s          Start or restart / stop the dev server",
    "  ! l                Dev server logs (l closes) // output",
    "  ! c                Custom prompt in a textarea: shift+enter / ctrl+j new line, esc twice drops a draft",
    "  ;                  Session palette: the row's harness and its state // agent claude codex terminal",
    "  ; Enter / ; ;      Attach the harness's session, or start it",
    "  ; Tab              Switch the harness the row uses (F12 follows)",
    "  ; n / ; r          Fresh conversation / back to the previous one",
    "  ; p                Full / normal permissions (Claude Code, Codex); restarts the session",
    "  ; d / ; x          Close / kill the highlighted other session, else the row's",
    "  ; g / ; z / ; c    Continue work / open in editor / custom prompt",
    "  Shift+Tab          Cycle primary harness (rows with no harness used yet)",
    "  F12 / Shift+F12    Enter the row's agent session / start one with a chosen harness // attach claude codex",
    "  F10 / Shift+F10    Enter / stop shell session (confirmation) // terminal attach kill",
    "  F11 / Shift+F11    Enter / stop diff session (confirmation)",
    "  C                  Close idle agent sessions: s / C this section, a whole board (confirmation) // cleanup kill stop sessions",
    "",
    "Organize",
    "  l                  Move to section: j/k pick, / searches or names a new one, Enter moves // group folder file new create",
    "  L                  Rename current section // group",
    "  D                  Dissolve current section; its worktrees go to the Inbox // remove delete group",
    "  b                  Record fork base (picker); b b confirms; never rebases // parent stack branch",
    "  u                  Work status: t w r n h y v d, a/p ready + verify in staging/production, x clears, m note // state progress done",
    "  W                  Notify me when the row is ready, green, merged or deployed; picking a set one cancels it // watch wait alert wake remind",
    "  R                  Restack (rebase) the row or its stack; /restack on conflict // sync update stack",
    "  S                  Restack every stack no agent is working in: s this section, a whole board",
    "  J / K              Move row, stack, or folded section // reorder sort",
    "",
    "Automations",
    "  Q                  Automations: running, queued and recent runs",
    "  A                  Pause / resume all automations",
    "  Ctrl+A             Pause / resume this row or its stack",
    "  Ctrl+Shift+A       Clear queued automations",
    "",
    "Manager",
    "  m                  Enter the manager session // fleet coordinator",
    "  M                  Manager palette; Enter / M M attaches or confirms the highlighted row",
    "  M d t o n a s      Digest, triage, merge order, nudge, audit, start next",
    "  M r / M m / M c    Ask about row / compact context / custom message",
    "  M N R D X P        Manager session: fresh, back, close, kill, permissions; Tab switches harness",
    "",
    "Global",
    "  n / N              New worktree in the Inbox / based on the selected branch // create add branch",
    "  Ctrl+N             New worktree in the Inbox, on a chosen host",
    "  Tab (in n prompt)  Cycle the new worktree's host; n remembers it",
    "  c                  Clean landed worktrees (all hosts) // cleanup remove delete prune sweep merged",
    "  h                  Removed-worktree history (H there: a removed row's timeline) // restore undo deleted archive",
    "  r / Ctrl+R         Refresh / clear derived caches (confirmation) // reload update fetch",
    "  , / .              wt source / dotfiles session",
    "  < / >              wt / dotfiles palette: Enter attach, n fresh, r back, d close, x kill, p permissions, Tab harness",
    "  < g / < m / < z    Slot palette: continue, compact, editor (c custom); > the same",
    "  O                  Open the main clone in the editor",
    "  P                  Performance overlay // cpu memory slow load processes",
    "  ?                  Help; / searches",
    "  q / Ctrl+C         Quit // exit close",
    "",
    "Review requests",
    "  p / Enter          Open PR",
    "  i                  Open linked issue",
    "  w                  Check out as a review worktree",
    "  d                  Dismiss until the PR changes",
    "  Tab                Fold / unfold requested reviews",
    "",
    "Removed worktrees (h)",
    "  Enter              Restore the worktree // undo undelete",
    "  p / i              Open recorded PR / issue",
    "  y                  Copy branch name",
    "  Ctrl+A             Pause / resume its automations",
    "  h / Esc            Back to worktrees",
    "",
    "Activity pane",
    "  ' / \"              Attention / all activity // logs feed output",
    "  x / X              Mark attention feed seen (attention view)",
    "  Ctrl+E / Ctrl+Y    Scroll the feed down / up (Ctrl+Shift+J / K too)",
    "  Esc                Back to the attention feed",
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
    "  key key            Re-press the opener to confirm (l l, ; ;, ! !)",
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

    /// docs/tui.md mirrors this table (AGENTS.md): every key here must be
    /// in one of its tables, backticked, or be a prefix key whose row names
    /// the keys that follow it (`M` naming `d t o n a s`). Entries that
    /// name no key (`Wheel`, the sync notation, prompt flags) are skipped.
    #[test]
    fn docs_mirror_every_key_is_in_tui_md() {
        let path = concat!(env!("CARGO_MANIFEST_DIR"), "/../../docs/tui.md");
        let doc = std::fs::read_to_string(path).expect("read docs/tui.md");
        let doc = DocKeys::parse(&doc);
        let mut missing = Vec::new();
        for line in LINES.iter().filter_map(|line| line.strip_prefix("  ")) {
            let Some((keys, _)) = split_aliases(line).0.trim().split_once("  ") else {
                continue;
            };
            for key in keys.split(" / ").flat_map(|key| key.split(", ")) {
                if !doc.documents(key.trim()) {
                    missing.push(format!("{key:?} (from {keys:?})"));
                }
            }
        }
        assert!(
            missing.is_empty(),
            "keys in the help table (crates/wt-tui/src/help.rs) that docs/tui.md does not mention:\n{}",
            missing.join("\n")
        );
    }

    struct DocKeys {
        spans: Vec<String>,
        /// Each table row's key-column spans and every span in the row.
        rows: Vec<(Vec<String>, Vec<String>)>,
    }

    impl DocKeys {
        fn parse(doc: &str) -> Self {
            let mut fenced = false;
            let text: String = doc
                .lines()
                .filter(|line| {
                    if line.starts_with("```") {
                        fenced = !fenced;
                        return false;
                    }
                    !fenced
                })
                .map(|line| format!("{line}\n"))
                .collect();
            let spans_of = |text: &str| -> Vec<String> {
                text.split('`')
                    .skip(1)
                    .step_by(2)
                    .map(str::to_owned)
                    .collect()
            };
            let rows = text
                .lines()
                .filter(|line| line.starts_with('|'))
                .filter_map(|line| {
                    let key = line.split('|').nth(1)?;
                    Some((spans_of(key), spans_of(line)))
                })
                .collect();
            Self {
                spans: spans_of(&text),
                rows,
            }
        }

        fn documents(&self, key: &str) -> bool {
            // `y on folded` and `Tab (in n prompt)` qualify where a key acts.
            let key = key.split(" (").next().unwrap_or(key);
            let key = key.split(" on ").next().unwrap_or(key).trim();
            if self
                .rows
                .iter()
                .any(|(_, spans)| spans.iter().any(|span| span == key))
            {
                return true;
            }
            let tokens: Vec<&str> = key.split_whitespace().collect();
            if let [prefix, rest @ ..] = tokens.as_slice()
                && !rest.is_empty()
                && self.rows.iter().any(|(keys, spans)| {
                    keys.iter().any(|span| span == prefix)
                        && rest.iter().all(|token| {
                            spans
                                .iter()
                                .any(|span| span.split([' ', '/']).any(|piece| piece == *token))
                        })
                })
            {
                return true;
            }
            if let Some((first, last)) = key.split_once('-')
                && first.chars().count() == 1
                && last.chars().count() == 1
            {
                return [first, last]
                    .iter()
                    .all(|end| self.spans.iter().any(|span| span == end));
            }
            !names_a_key(key)
        }
    }

    fn names_a_key(key: &str) -> bool {
        key.split_whitespace().all(|token| {
            token.chars().count() == 1
                || (token.starts_with('<') && token.ends_with('>'))
                || ["Ctrl+", "Shift+", "F1"]
                    .iter()
                    .any(|prefix| token.starts_with(prefix))
                || [
                    "Enter", "Esc", "Tab", "Space", "Home", "End", "PgUp", "PgDn",
                ]
                .contains(&token)
        })
    }
}
