//! The keys every list-like layer shares: one movement keymap, and the
//! search that `/` starts. Pickers, confirmations, the yank menu, help and
//! log overlays read keys through here so a key means the same thing in each.

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

use crate::{LineEditor, editor::EditResult};

/// How far a page key moves a list's cursor.
const PAGE: usize = 5;

/// One cursor move in a list.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Step {
    Up,
    Down,
    PageUp,
    PageDown,
    Top,
    Bottom,
}

impl Step {
    /// The position this step reaches from `at` in a list of `count`.
    pub(crate) fn apply(self, at: usize, count: usize) -> usize {
        let last = count.saturating_sub(1);
        match self {
            Self::Up => at.saturating_sub(1),
            Self::Down => at.saturating_add(1).min(last),
            Self::PageUp => at.saturating_sub(PAGE),
            Self::PageDown => at.saturating_add(PAGE).min(last),
            Self::Top => 0,
            Self::Bottom => last,
        }
    }

    /// The key an overlay's scroll keymap reads for this step.
    pub(crate) fn key(self) -> KeyEvent {
        KeyEvent::from(match self {
            Self::Up => KeyCode::Up,
            Self::Down => KeyCode::Down,
            Self::PageUp => KeyCode::PageUp,
            Self::PageDown => KeyCode::PageDown,
            Self::Top => KeyCode::Home,
            Self::Bottom => KeyCode::End,
        })
    }
}

/// The standard movement keys outside a search: `j`/`k`, arrows and
/// `Ctrl+N`/`Ctrl+P` step; page keys and `Ctrl+D`/`Ctrl+U` page; `g`/`G`
/// and `Home`/`End` jump to the edges.
pub(crate) fn step(key: KeyEvent) -> Option<Step> {
    if let Some(step) = search_step(key) {
        return Some(step);
    }
    let control = key.modifiers.contains(KeyModifiers::CONTROL);
    Some(match key.code {
        KeyCode::Char('j') => Step::Down,
        KeyCode::Char('k') => Step::Up,
        KeyCode::Char('d') if control => Step::PageDown,
        KeyCode::Char('u') if control => Step::PageUp,
        KeyCode::Home => Step::Top,
        KeyCode::End => Step::Bottom,
        KeyCode::Char('g') if !control => Step::Top,
        KeyCode::Char('G') if !control => Step::Bottom,
        _ => return None,
    })
}

/// The movement keys a search leaves to the list: none that types.
fn search_step(key: KeyEvent) -> Option<Step> {
    let control = key.modifiers.contains(KeyModifiers::CONTROL);
    Some(match key.code {
        KeyCode::Down => Step::Down,
        KeyCode::Up => Step::Up,
        KeyCode::Char('n' | 'j') if control => Step::Down,
        KeyCode::Char('p' | 'k') if control => Step::Up,
        KeyCode::PageDown => Step::PageDown,
        KeyCode::PageUp => Step::PageUp,
        _ => return None,
    })
}

/// `Esc`, `q` or `Ctrl+C`: the keys that close a layer whose keys are
/// not typed text.
pub(crate) fn closes(key: KeyEvent) -> bool {
    let control = key.modifiers.contains(KeyModifiers::CONTROL);
    matches!(key.code, KeyCode::Esc)
        || (key.code == KeyCode::Char('q') && !control)
        || (control && key.code == KeyCode::Char('c'))
}

/// `/`, which starts a search.
pub(crate) fn starts_search(key: KeyEvent) -> bool {
    key.code == KeyCode::Char('/') && !key.modifiers.contains(KeyModifiers::CONTROL)
}

/// What a key did to a search being typed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum SearchKey {
    /// The query changed.
    Edited,
    Unchanged,
    /// A move in the narrowed list; letters are the query's.
    Move(Step),
    /// `Enter`: a picker chooses the highlighted match, help runs it, and a
    /// log overlay stops typing and keeps the filter.
    Submit,
    /// `Esc` (or `Backspace` on an empty query): the query is gone and
    /// typing stopped. A second `Esc` is the layer's own.
    Cleared,
    /// `Ctrl+C` closes the layer from inside its search.
    Close,
}

/// A query that narrows a list, and whether keys are typing into it.
#[derive(Clone, Debug, Default)]
pub struct ListSearch {
    pub editor: LineEditor,
    pub typing: bool,
}

impl ListSearch {
    /// A search the person just started with `/`.
    pub fn started() -> Self {
        Self {
            typing: true,
            ..Self::default()
        }
    }

    pub fn text(&self) -> String {
        self.editor.text()
    }

    /// The query as matched: trimmed, any case.
    pub fn needle(&self) -> String {
        self.editor.text().trim().to_lowercase()
    }

    pub fn is_empty(&self) -> bool {
        self.needle().is_empty()
    }

    /// Whether `text` contains the query, in any case.
    pub fn matches(&self, text: &str) -> bool {
        let needle = self.needle();
        needle.is_empty() || text.to_lowercase().contains(&needle)
    }

    /// A key while typing.
    pub(crate) fn input(&mut self, key: KeyEvent) -> SearchKey {
        if let Some(step) = search_step(key) {
            return SearchKey::Move(step);
        }
        if key.modifiers.contains(KeyModifiers::CONTROL) && key.code == KeyCode::Char('c') {
            return SearchKey::Close;
        }
        match self.editor.input(key) {
            EditResult::Cancel => {
                *self = Self::default();
                SearchKey::Cleared
            }
            EditResult::Submit => SearchKey::Submit,
            EditResult::Changed => SearchKey::Edited,
            EditResult::Unchanged => SearchKey::Unchanged,
        }
    }

    pub(crate) fn paste(&mut self, text: &str) {
        self.typing = true;
        self.editor.paste(text);
    }
}

/// What a read-only overlay's search did with a key.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum OverlaySearch {
    /// The search took the key; whether anything changed.
    Took(bool),
    /// Close the overlay.
    Close,
}

/// The search keys of a scrolling log overlay that `/` narrows,
/// before its own close and scroll keys: `/` starts typing, `Enter` stops
/// and keeps the filter, `Esc` clears a query before it closes anything.
/// `None` leaves the key to the overlay.
pub(crate) fn overlay_search(
    search: &mut ListSearch,
    key: KeyEvent,
    scroll: &mut usize,
    maximum: usize,
    height: usize,
) -> Option<OverlaySearch> {
    let control = key.modifiers.contains(KeyModifiers::CONTROL);
    if search.typing {
        return Some(match search.input(key) {
            SearchKey::Move(step) => {
                OverlaySearch::Took(super::overlay_scroll(step.key(), scroll, maximum, height))
            }
            SearchKey::Submit => {
                search.typing = false;
                OverlaySearch::Took(true)
            }
            SearchKey::Cleared | SearchKey::Edited => {
                *scroll = 0;
                OverlaySearch::Took(true)
            }
            SearchKey::Close => OverlaySearch::Close,
            SearchKey::Unchanged => OverlaySearch::Took(false),
        });
    }
    if (key.code == KeyCode::Esc || (control && key.code == KeyCode::Char('c')))
        && !search.text().is_empty()
    {
        *search = ListSearch::default();
        *scroll = 0;
        return Some(OverlaySearch::Took(true));
    }
    if starts_search(key) {
        search.typing = true;
        return Some(OverlaySearch::Took(true));
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key(code: KeyCode) -> KeyEvent {
        KeyEvent::from(code)
    }

    #[test]
    fn the_standard_keys_move_and_letters_type_only_in_a_search() {
        assert_eq!(step(key(KeyCode::Char('j'))), Some(Step::Down));
        assert_eq!(step(key(KeyCode::Char('k'))), Some(Step::Up));
        assert_eq!(step(key(KeyCode::Char('g'))), Some(Step::Top));
        assert_eq!(step(key(KeyCode::Char('G'))), Some(Step::Bottom));
        assert_eq!(step(key(KeyCode::End)), Some(Step::Bottom));
        assert_eq!(
            step(KeyEvent::new(KeyCode::Char('d'), KeyModifiers::CONTROL)),
            Some(Step::PageDown)
        );
        assert_eq!(step(key(KeyCode::Char('x'))), None);
        let mut search = ListSearch::started();
        assert_eq!(search.input(key(KeyCode::Char('j'))), SearchKey::Edited);
        assert_eq!(
            search.input(key(KeyCode::Down)),
            SearchKey::Move(Step::Down)
        );
        assert_eq!(
            search.input(KeyEvent::new(KeyCode::Char('p'), KeyModifiers::CONTROL)),
            SearchKey::Move(Step::Up)
        );
        assert_eq!(search.text(), "j");
        assert!(search.matches("Jump"));
        assert!(!search.matches("other"));
        assert_eq!(search.input(key(KeyCode::Esc)), SearchKey::Cleared);
        assert!(search.text().is_empty() && !search.typing);
    }

    #[test]
    fn steps_stay_inside_the_list() {
        assert_eq!(Step::Down.apply(2, 3), 2);
        assert_eq!(Step::Up.apply(0, 3), 0);
        assert_eq!(Step::PageDown.apply(1, 4), 3);
        assert_eq!(Step::Bottom.apply(0, 0), 0);
    }

    #[test]
    fn an_overlay_search_clears_before_the_overlay_closes() {
        let mut search = ListSearch::default();
        let mut scroll = 4;
        assert_eq!(
            overlay_search(&mut search, key(KeyCode::Esc), &mut scroll, 9, 10),
            None
        );
        assert_eq!(
            overlay_search(&mut search, key(KeyCode::Char('/')), &mut scroll, 9, 10),
            Some(OverlaySearch::Took(true))
        );
        overlay_search(&mut search, key(KeyCode::Char('q')), &mut scroll, 9, 10);
        assert_eq!((search.text().as_str(), scroll), ("q", 0));
        overlay_search(&mut search, key(KeyCode::Enter), &mut scroll, 9, 10);
        assert!(!search.typing && search.text() == "q");
        // j scrolls the kept filter; Esc clears it, and only then closes.
        assert_eq!(
            overlay_search(&mut search, key(KeyCode::Char('j')), &mut scroll, 9, 10),
            None
        );
        assert_eq!(
            overlay_search(&mut search, key(KeyCode::Esc), &mut scroll, 9, 10),
            Some(OverlaySearch::Took(true))
        );
        assert!(search.text().is_empty());
        assert_eq!(
            overlay_search(&mut search, key(KeyCode::Esc), &mut scroll, 9, 10),
            None
        );
    }
}
