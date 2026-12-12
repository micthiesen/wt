//! Running help ('?') entries: the board-level entries of the key table are
//! runnable. Running one closes help and feeds its keys to the board's input
//! path as if they were typed with help closed, so the key table is the only
//! list of what the board can do.

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

use super::list_keys::{self, SearchKey, Step};
use super::{InputResult, Interaction, ListSearch, Model};

/// The key-table sections that act on the board. The rest describe keys
/// inside other layers (menus, modals, sub-views) or notation.
const BOARD_SECTIONS: &[&str] = &[
    "Navigation",
    "Worktree",
    "Pull request",
    "Sessions",
    "Organize",
    "Automations",
    "Manager",
    "Global",
];

/// One runnable key-table entry, or one key of an entry that lists several.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Command {
    pub section: &'static str,
    /// The key column as drawn for this command.
    pub keys_label: String,
    pub meaning: String,
    /// The help line's hidden search words.
    pub aliases: &'static str,
    pub keys: Vec<KeyEvent>,
}

/// What each line of the key table runs, by index into `help::LINES`. An
/// entry whose key column holds alternatives ('i / I') runs one command per
/// key only when its meaning splits into as many halves; one whose keys
/// cannot be typed as a sequence ('j / k, arrows', 'a <letter>', 'y on
/// folded') or whose halves do not line up runs nothing, as do headings and
/// entries outside the board sections. Help's own key runs nothing either.
pub(crate) fn line_commands() -> Vec<Vec<Command>> {
    let mut section = None;
    let mut out = Vec::with_capacity(crate::help::LINES.len());
    for line in crate::help::LINES {
        let mut runs = Vec::new();
        if line.is_empty() {
            section = None;
        } else if let Some(entry) = line.strip_prefix("  ") {
            let (drawn, aliases) = crate::help::split_aliases(entry);
            if let (Some(section), Some((column, meaning))) = (section, drawn.split_once("  ")) {
                runs = entry_commands(section, column.trim(), meaning.trim(), aliases);
            }
        } else {
            section = BOARD_SECTIONS.iter().copied().find(|name| name == line);
        }
        out.push(runs);
    }
    out
}

/// Every runnable command of the key table, in its order.
#[cfg(test)]
pub(crate) fn commands() -> Vec<Command> {
    line_commands().into_iter().flatten().collect()
}

fn entry_commands(
    section: &'static str,
    column: &str,
    meaning: &str,
    aliases: &'static str,
) -> Vec<Command> {
    let alternatives: Vec<&str> = column.split(" / ").collect();
    // 'j / k, arrows' lists keys for one meaning, not keys to type.
    if alternatives.iter().any(|keys| keys.contains(", ")) {
        return Vec::new();
    }
    let halves: Vec<&str> = if alternatives.len() == 1 {
        vec![meaning]
    } else {
        meaning.split(" / ").collect()
    };
    if halves.len() != alternatives.len() {
        return Vec::new();
    }
    let Some(sequences) = alternatives
        .iter()
        .map(|keys| sequence(keys))
        .collect::<Option<Vec<_>>>()
    else {
        return Vec::new();
    };
    if sequences == [vec![plain('?')]] {
        return Vec::new();
    }
    alternatives
        .iter()
        .zip(halves)
        .zip(sequences)
        .map(|((label, half), keys)| Command {
            section,
            keys_label: (*label).to_owned(),
            meaning: capitalized(half.trim()),
            aliases,
            keys,
        })
        .collect()
}

/// A half that starts mid-sentence reads as an entry of its own; 'wt' keeps
/// its case.
fn capitalized(text: &str) -> String {
    if text.starts_with("wt ") {
        return text.to_owned();
    }
    let mut chars = text.chars();
    chars
        .next()
        .map(|first| first.to_uppercase().chain(chars).collect())
        .unwrap_or_default()
}

fn plain(ch: char) -> KeyEvent {
    KeyEvent::new(KeyCode::Char(ch), KeyModifiers::NONE)
}

/// One key, or a prefix key and the key it opens ('! m', '; n'). Longer
/// columns list several keys of one layer ('M d t o n a s') and are not
/// one sequence.
pub(crate) fn sequence(column: &str) -> Option<Vec<KeyEvent>> {
    let keys = column.split(' ').map(key).collect::<Option<Vec<_>>>()?;
    (1..=2).contains(&keys.len()).then_some(keys)
}

/// A key as the key table names it: 'o', 'N', 'Ctrl+D', 'Shift+F12',
/// 'Space', 'Shift+Tab'. Uppercase letters carry Shift, as terminals
/// report them.
pub(crate) fn key(name: &str) -> Option<KeyEvent> {
    let mut modifiers = KeyModifiers::NONE;
    let mut rest = name;
    loop {
        if let Some(after) = rest.strip_prefix("Ctrl+").filter(|after| !after.is_empty()) {
            modifiers |= KeyModifiers::CONTROL;
            rest = after;
        } else if let Some(after) = rest
            .strip_prefix("Shift+")
            .filter(|after| !after.is_empty())
        {
            modifiers |= KeyModifiers::SHIFT;
            rest = after;
        } else {
            break;
        }
    }
    let control = modifiers.contains(KeyModifiers::CONTROL);
    let shift = modifiers.contains(KeyModifiers::SHIFT);
    let code = match rest {
        "Enter" => KeyCode::Enter,
        "Esc" => KeyCode::Esc,
        "Tab" if shift => KeyCode::BackTab,
        "Tab" => KeyCode::Tab,
        "Space" => KeyCode::Char(' '),
        "PgUp" => KeyCode::PageUp,
        "PgDn" => KeyCode::PageDown,
        "Home" => KeyCode::Home,
        "End" => KeyCode::End,
        "Backspace" => KeyCode::Backspace,
        _ if rest.len() > 1 && rest.starts_with('F') => {
            KeyCode::F(rest[1..].parse().ok().filter(|n| (1..=12).contains(n))?)
        }
        _ => {
            let mut chars = rest.chars();
            let ch = chars.next()?;
            if chars.next().is_some() {
                return None;
            }
            // A Ctrl letter is the lowercase letter with Control held,
            // unless the table names Shift too.
            if control && !shift && ch.is_ascii_uppercase() {
                KeyCode::Char(ch.to_ascii_lowercase())
            } else {
                if ch.is_ascii_uppercase() {
                    modifiers |= KeyModifiers::SHIFT;
                }
                KeyCode::Char(ch)
            }
        }
    };
    Some(KeyEvent::new(code, modifiers))
}

impl Model {
    pub(super) fn open_help(&mut self) -> InputResult {
        self.help = true;
        self.help_cursor = 0;
        self.help_scroll = 0;
        self.help_follow = false;
        InputResult::Draw
    }

    fn close_help(&mut self) -> InputResult {
        self.help = false;
        self.help_search.typing = false;
        InputResult::Draw
    }

    /// Back to the first entry, after the query changed.
    fn help_top(&mut self) -> InputResult {
        self.help_cursor = 0;
        self.help_scroll = 0;
        self.help_follow = true;
        InputResult::Draw
    }

    fn help_move(&mut self, step: Step) -> InputResult {
        let count = crate::render::help_stops(self).len();
        let at = self.help_cursor.min(count.saturating_sub(1));
        let next = step.apply(at, count);
        if next == self.help_cursor {
            return InputResult::Unchanged;
        }
        self.help_cursor = next;
        self.help_follow = true;
        InputResult::Draw
    }

    /// Keys while help is open, except the Enter that runs an entry (see
    /// [Model::command_to_run]). The cursor moves over entries; the draw
    /// scrolls to keep it on screen.
    pub(super) fn help_input(&mut self, key: KeyEvent) -> InputResult {
        let control = key.modifiers.contains(KeyModifiers::CONTROL);
        if self.help_search.typing {
            let had_query = !self.help_search.text().is_empty();
            return match self.help_search.input(key) {
                SearchKey::Move(step) => self.help_move(step),
                SearchKey::Edited => self.help_top(),
                SearchKey::Cleared if had_query => self.help_top(),
                SearchKey::Cleared => InputResult::Draw,
                SearchKey::Close => self.close_help(),
                // Enter on an entry that cannot run.
                SearchKey::Submit | SearchKey::Unchanged => InputResult::Unchanged,
            };
        }
        if (key.code == KeyCode::Esc || (control && key.code == KeyCode::Char('c')))
            && !self.help_search.text().is_empty()
        {
            self.help_search = ListSearch::default();
            return self.help_top();
        }
        if list_keys::starts_search(key) {
            self.help_search.typing = true;
            return InputResult::Draw;
        }
        if list_keys::closes(key) || key.code == KeyCode::Char('?') {
            return self.close_help();
        }
        match list_keys::step(key) {
            Some(step) => self.help_move(step),
            None => InputResult::Unchanged,
        }
    }

    /// Enter on a runnable help entry: close help and hand back the entry's
    /// keys. 'None' when help is not what takes this key, or the entry under
    /// the cursor runs nothing.
    pub(super) fn command_to_run(&mut self, key: KeyEvent) -> Option<Vec<KeyEvent>> {
        if key.code != KeyCode::Enter
            || !key.modifiers.is_empty()
            || !self.help
            || !matches!(self.interaction, Interaction::None)
            || self.title_prompt.is_some()
            || self.board_search.is_some()
            || self.command_line.is_some()
            || self.yank.is_some()
        {
            return None;
        }
        let keys = crate::render::help_stops(self)
            .into_iter()
            .nth(self.help_cursor)?
            .keys?;
        self.close_help();
        Some(keys)
    }

    /// Type a command's keys on the board. A prefix key must leave a layer
    /// open for the next key to land in: when it does not (its menu was
    /// refused, a request went to a host), the rest is not typed, so a
    /// second key never acts on the board in its place.
    pub(super) fn run_keys(&mut self, keys: Vec<KeyEvent>, height: usize) -> InputResult {
        self.keys_settle = None;
        let count = keys.len();
        for (at, key) in keys.into_iter().enumerate() {
            let result = self.input(key, height);
            let last = at + 1 == count;
            match result {
                InputResult::Unchanged if last || !self.layer_open() => return InputResult::Draw,
                InputResult::Draw if !last && self.layer_open() => {}
                InputResult::Unchanged => {}
                result => return result,
            }
        }
        InputResult::Draw
    }
}

#[cfg(test)]
mod tests {
    use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
    use wt_runtime::{SourceSnapshot, SourceState};

    use super::*;
    use crate::{Board, BoardRow, BoardSection};

    fn model() -> Model {
        let rows = ["one", "two", "three"]
            .iter()
            .enumerate()
            .map(|(index, slug)| BoardRow {
                key: (*slug).into(),
                slug: (*slug).into(),
                title: format!("Title {slug}"),
                branch: format!("branch-{slug}"),
                id: wt_core::WorktreeId::from_index(index as u16),
                ..BoardRow::default()
            })
            .collect();
        let board = Board {
            rows,
            sections: vec![BoardSection {
                key: "Batch".into(),
                title: "Batch".into(),
                folded: false,
                rows: vec![0, 1, 2],
            }],
            ..Board::default()
        };
        let mut model = Model::default();
        model.apply(SourceSnapshot::test_live(
            Some(board),
            SourceState::Ready,
            wt_core::Domain::Git,
        ));
        model.select(1);
        model
    }

    /// A board whose palettes open, from their own fixtures.
    fn palette_model() -> Model {
        let mut model = Model::default();
        model.apply(SourceSnapshot::test_live(
            Some(crate::menus::palette::fixtures::board()),
            SourceState::Ready,
            wt_core::Domain::Git,
        ));
        model.select(0);
        model
    }

    /// What a key left on screen, enough to tell two paths apart.
    fn state(model: &Model) -> String {
        let interaction = match &model.interaction {
            Interaction::Picker(picker) => format!("picker {}", picker.title),
            Interaction::Confirm(confirm) => format!("confirm {}", confirm.title),
            Interaction::Text(prompt) => format!("text {}", prompt.prompt),
            Interaction::Log { title, .. } => format!("log {title}"),
            Interaction::Loading(loading) => format!("loading {}", loading.title),
            other => format!("{:?}", std::mem::discriminant(other)),
        };
        format!(
            "{interaction} | selected {:?} | help {} | perf {} | yank {:?} | history {} | title {} | search {} | command {} | toast {:?} | background {:?}",
            model.selected,
            model.help,
            model.show_perf,
            model.yank,
            model.history.active,
            model.title_prompt.is_some(),
            model.board_search.is_some(),
            model.command_line.is_some(),
            model.toast,
            model.background,
        )
    }

    /// Help with the cursor on the entry that runs `keys`.
    fn help_on(model: &mut Model, keys: &[KeyEvent]) {
        model.input(KeyEvent::from(KeyCode::Char('?')), 20);
        model.help_cursor = crate::render::help_stops(model)
            .iter()
            .position(|stop| stop.keys.as_deref() == Some(keys))
            .unwrap_or_else(|| panic!("no help entry runs {keys:?}"));
    }

    #[test]
    fn every_runnable_help_row_is_a_key_sequence_from_its_help_line() {
        let all = commands();
        assert!(all.len() > 40, "help runs the board's keys");
        assert_eq!(line_commands().len(), crate::help::LINES.len());
        for command in &all {
            assert!(BOARD_SECTIONS.contains(&command.section));
            assert_eq!(
                sequence(&command.keys_label).as_ref(),
                Some(&command.keys),
                "{command:?}"
            );
            assert!(!command.meaning.is_empty() && !command.meaning.contains(" // "));
        }
        let labels: Vec<&str> = all.iter().map(|c| c.keys_label.as_str()).collect();
        // A column of alternatives becomes one command per key with its half.
        let refresh = all.iter().find(|c| c.keys_label == "Ctrl+R").unwrap();
        assert_eq!(refresh.meaning, "Clear derived caches (confirmation)");
        assert_eq!(
            refresh.keys,
            [KeyEvent::new(KeyCode::Char('r'), KeyModifiers::CONTROL)]
        );
        assert!(labels.contains(&"Shift+F10"));
        // Not typeable, or help's own key: left out.
        for missing in ["?", "j / k, arrows", "j", "y on folded", "M d t o n a s"] {
            assert!(!labels.contains(&missing), "{missing}");
        }
        assert_eq!(
            key("Shift+Tab"),
            Some(KeyEvent::new(KeyCode::BackTab, KeyModifiers::SHIFT))
        );
        assert_eq!(
            key("N"),
            Some(KeyEvent::new(KeyCode::Char('N'), KeyModifiers::SHIFT))
        );
        assert_eq!(key("<letter>"), None);
    }

    #[test]
    fn running_a_row_does_what_typing_its_keys_does() {
        let mut sequences = 0;
        for command in commands() {
            let mut typed = palette_model();
            let first = typed.input(command.keys[0], 20);
            let mut typed_result = first;
            // A prefix that opens nothing ends the run; typing on would
            // hand the next key to the board.
            if typed.layer_open() {
                sequences += usize::from(command.keys.len() > 1);
                for key in &command.keys[1..] {
                    typed_result = typed.input(*key, 20);
                }
            }
            let mut ran = palette_model();
            help_on(&mut ran, &command.keys);
            let ran_result = ran.input(KeyEvent::from(KeyCode::Enter), 20);
            if !matches!(typed_result, InputResult::Unchanged) {
                assert_eq!(ran_result, typed_result, "{command:?}");
            }
            assert_eq!(state(&ran), state(&typed), "{command:?}");
        }
        assert!(sequences > 0, "some two-key row ran its second key");
    }

    #[test]
    fn help_search_moves_the_cursor_over_matches_and_enter_runs_one() {
        let mut model = palette_model();
        model.input(KeyEvent::from(KeyCode::Char('?')), 20);
        model.input(KeyEvent::from(KeyCode::Char('/')), 20);
        for letter in "caches".chars() {
            model.input(KeyEvent::from(KeyCode::Char(letter)), 20);
        }
        assert_eq!(model.help_search.text(), "caches");
        let stops = crate::render::help_stops(&model);
        // The cursor starts on the first match, the refresh row's first key.
        assert_eq!(model.help_cursor, 0);
        assert_eq!(
            stops[0].keys.as_deref(),
            Some(&[KeyEvent::from(KeyCode::Char('r'))][..])
        );
        model.input(KeyEvent::from(KeyCode::Down), 20);
        assert_eq!(model.help_cursor, 1);
        let mut typed = palette_model();
        let typed_result =
            typed.input(KeyEvent::new(KeyCode::Char('r'), KeyModifiers::CONTROL), 20);
        assert_eq!(
            model.input(KeyEvent::from(KeyCode::Enter), 20),
            typed_result
        );
        assert!(!model.help);
        assert_eq!(state(&model), state(&typed));
    }

    #[test]
    fn help_types_after_slash_and_esc_clears_then_closes() {
        let mut model = model();
        model.input(KeyEvent::from(KeyCode::Char('?')), 20);
        model.input(KeyEvent::from(KeyCode::Char('j')), 20);
        assert_eq!(model.help_cursor, 1, "j moves outside a search");
        model.input(KeyEvent::from(KeyCode::Char('/')), 20);
        for letter in "kill".chars() {
            model.input(KeyEvent::from(KeyCode::Char(letter)), 20);
        }
        assert_eq!(model.help_search.text(), "kill", "j/k type, never move");
        assert_eq!(model.help_cursor, 0);
        model.input(KeyEvent::from(KeyCode::Esc), 20);
        assert!(model.help_search.text().is_empty() && model.help);
        model.input(KeyEvent::from(KeyCode::Esc), 20);
        assert!(!model.help);
    }

    #[test]
    fn enter_on_an_entry_that_cannot_run_does_nothing() {
        let mut model = model();
        model.input(KeyEvent::from(KeyCode::Char('?')), 20);
        // The first entry, 'j / k, arrows', names keys for one meaning.
        assert!(crate::render::help_stops(&model)[0].keys.is_none());
        let result = model.input(KeyEvent::from(KeyCode::Enter), 20);
        assert_eq!(result, InputResult::Unchanged);
        assert!(model.help);
    }

    #[test]
    fn help_runs_the_command_line() {
        let mut model = model();
        help_on(&mut model, &[plain(':')]);
        model.input(KeyEvent::from(KeyCode::Enter), 20);
        assert!(!model.help);
        assert!(model.command_line.is_some());
    }

    #[test]
    fn a_prefix_that_opens_nothing_stops_the_run() {
        // 'a' on a board with no actions opens no palette: 'd' must not
        // reach the board, where it removes the worktree.
        let mut model = model();
        help_on(
            &mut model,
            &[
                KeyEvent::from(KeyCode::Char('a')),
                KeyEvent::from(KeyCode::Char('d')),
            ],
        );
        let result = model.input(KeyEvent::from(KeyCode::Enter), 20);
        assert!(
            !matches!(
                &result,
                InputResult::Action(crate::UiAction::PrepareRemove { .. })
            ),
            "{result:?}"
        );
        assert!(!matches!(model.interaction, Interaction::Confirm(_)));
    }
}
