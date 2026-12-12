//! The command palette (':'): the board-level entries of the '?' key table,
//! made runnable. Running one feeds its keys to the board's input path as if
//! they were typed with the palette closed, so the key table is the only
//! list of what the board can do.

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

use super::list_keys::{ListSearch, SearchKey};
use super::{InputResult, Interaction, Model};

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

impl Command {
    fn matches(&self, search: &ListSearch) -> bool {
        search.matches(&format!(
            "{}  {} {}",
            self.keys_label, self.meaning, self.aliases
        ))
    }
}

/// The open palette: what is typed, and the highlighted command (an index
/// into [commands]).
#[derive(Clone, Debug)]
pub struct CommandPalette {
    pub search: ListSearch,
    pub selected: usize,
}

impl Default for CommandPalette {
    fn default() -> Self {
        Self {
            search: ListSearch::started(),
            selected: 0,
        }
    }
}

impl CommandPalette {
    /// Indexes of the commands the query leaves, in table order.
    pub(crate) fn matches(&self, commands: &[Command]) -> Vec<usize> {
        (0..commands.len())
            .filter(|&index| commands[index].matches(&self.search))
            .collect()
    }
}

/// Every runnable command of the key table, in its order. An entry whose
/// key column holds alternatives ('i / I') becomes one command per key only
/// when its meaning splits into as many halves; one whose keys cannot be
/// typed as a sequence ('j / k, arrows', '! <letter>', 'y on folded') or
/// whose halves do not line up is left out. The palette's own key is too.
pub(crate) fn commands() -> Vec<Command> {
    let mut section = None;
    let mut out = Vec::new();
    for line in crate::help::LINES {
        if line.is_empty() {
            section = None;
            continue;
        }
        let Some(entry) = line.strip_prefix("  ") else {
            section = BOARD_SECTIONS.iter().copied().find(|name| name == line);
            continue;
        };
        let Some(section) = section else { continue };
        let (drawn, aliases) = crate::help::split_aliases(entry);
        let Some((column, meaning)) = drawn.split_once("  ") else {
            continue;
        };
        out.extend(entry_commands(
            section,
            column.trim(),
            meaning.trim(),
            aliases,
        ));
    }
    out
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
    alternatives
        .iter()
        .zip(halves)
        .zip(sequences)
        .filter(|(_, keys)| *keys != [plain(':')])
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
    pub(super) fn open_commands(&mut self) -> InputResult {
        self.commands = Some(CommandPalette::default());
        self.toast = None;
        InputResult::Draw
    }

    /// Keys while the palette is open, except the Enter that runs a
    /// command (see [Model::command_to_run]). It is always typing: letters
    /// are the query, arrows and Ctrl+N / Ctrl+P move.
    pub(super) fn commands_input(&mut self, key: KeyEvent) -> InputResult {
        let Some(palette) = self.commands.as_mut() else {
            return InputResult::Unchanged;
        };
        let all = commands();
        let was_empty = palette.search.text().is_empty();
        match palette.search.input(key) {
            SearchKey::Move(step) => {
                let matches = palette.matches(&all);
                let at = matches
                    .iter()
                    .position(|&index| index == palette.selected)
                    .unwrap_or(0);
                if let Some(&next) = matches.get(step.apply(at, matches.len())) {
                    palette.selected = next;
                }
                InputResult::Draw
            }
            SearchKey::Edited => {
                palette.selected = palette.matches(&all).first().copied().unwrap_or(0);
                InputResult::Draw
            }
            SearchKey::Cleared if !was_empty => {
                palette.search = ListSearch::started();
                palette.selected = 0;
                InputResult::Draw
            }
            SearchKey::Cleared | SearchKey::Close => {
                self.commands = None;
                InputResult::Draw
            }
            // Enter with no match left runs nothing.
            SearchKey::Submit | SearchKey::Unchanged => InputResult::Unchanged,
        }
    }

    /// Enter on the open palette: close it and hand back the highlighted
    /// command's keys. 'None' when the palette is not what takes this key.
    pub(super) fn command_to_run(&mut self, key: KeyEvent) -> Option<Vec<KeyEvent>> {
        if key.code != KeyCode::Enter
            || !key.modifiers.is_empty()
            || !matches!(self.interaction, Interaction::None)
            || self.title_prompt.is_some()
        {
            return None;
        }
        let palette = self.commands.as_ref()?;
        let all = commands();
        let keys = palette
            .matches(&all)
            .contains(&palette.selected)
            .then(|| all[palette.selected].keys.clone())?;
        self.commands = None;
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
            "{interaction} | selected {:?} | help {} | perf {} | yank {:?} | history {} | title {} | search {} | palette {} | toast {:?} | background {:?}",
            model.selected,
            model.help,
            model.show_perf,
            model.yank,
            model.history.active,
            model.title_prompt.is_some(),
            model.board_search.is_some(),
            model.commands.is_some(),
            model.toast,
            model.background,
        )
    }

    #[test]
    fn every_palette_row_is_a_key_sequence_from_its_help_line() {
        let all = commands();
        assert!(all.len() > 40, "the palette lists the board's keys");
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
        // A column of alternatives becomes one row per key with its half.
        let refresh = all.iter().find(|c| c.keys_label == "Ctrl+R").unwrap();
        assert_eq!(refresh.meaning, "Clear derived caches (confirmation)");
        assert_eq!(
            refresh.keys,
            [KeyEvent::new(KeyCode::Char('r'), KeyModifiers::CONTROL)]
        );
        assert!(labels.contains(&"Shift+F10"));
        // Not typeable, or not this palette's: left out.
        for missing in [":", "j / k, arrows", "j", "y on folded", "M d t o n a s"] {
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
        for (index, command) in commands().iter().enumerate() {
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
            ran.input(KeyEvent::from(KeyCode::Char(':')), 20);
            ran.commands.as_mut().unwrap().selected = index;
            let ran_result = ran.input(KeyEvent::from(KeyCode::Enter), 20);
            if !matches!(typed_result, InputResult::Unchanged) {
                assert_eq!(ran_result, typed_result, "{command:?}");
            }
            assert_eq!(state(&ran), state(&typed), "{command:?}");
        }
        assert!(sequences > 0, "some two-key row ran its second key");
    }

    #[test]
    fn the_palette_types_from_the_start_and_esc_clears_then_closes() {
        let mut model = model();
        model.input(KeyEvent::from(KeyCode::Char(':')), 20);
        for letter in "kill".chars() {
            model.input(KeyEvent::from(KeyCode::Char(letter)), 20);
        }
        let all = commands();
        let palette = model.commands.as_ref().unwrap();
        assert_eq!(palette.search.text(), "kill", "j/k type, never move");
        let first = palette.selected;
        assert!(all[first].matches(&palette.search));
        model.input(KeyEvent::from(KeyCode::Down), 20);
        let palette = model.commands.as_ref().unwrap();
        assert!(palette.selected > first && all[palette.selected].matches(&palette.search));
        model.input(KeyEvent::from(KeyCode::Esc), 20);
        assert!(model.commands.as_ref().unwrap().search.text().is_empty());
        model.input(KeyEvent::from(KeyCode::Esc), 20);
        assert!(model.commands.is_none());
    }

    #[test]
    fn a_prefix_that_opens_nothing_stops_the_run() {
        // 'a' on a board with no actions opens no palette: 'd' must not
        // reach the board, where it removes the worktree.
        let mut model = model();
        let index = commands()
            .iter()
            .position(|command| command.keys_label == "a d")
            .unwrap();
        model.input(KeyEvent::from(KeyCode::Char(':')), 20);
        model.commands.as_mut().unwrap().selected = index;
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
