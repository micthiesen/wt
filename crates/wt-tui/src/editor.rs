use std::cell::Cell;

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use unicode_width::UnicodeWidthChar;

/// One Unicode-aware editor shared by footer prompts, picker filters and
/// the textarea that free text which may run long is typed into.
/// Cursor indices are characters, never byte offsets into a UTF-8 string.
#[derive(Clone, Debug, Default)]
pub struct LineEditor {
    chars: Vec<char>,
    cursor: usize,
    area: Option<Area>,
}

/// What a textarea keeps beyond the text: how it was last drawn, so up and
/// down move by the rows on screen, and whether a leave is waiting for its
/// second press.
#[derive(Clone, Debug, Default)]
struct Area {
    /// Whether the text may hold line breaks.
    breaks: bool,
    /// The width the rows were last laid out at; 0 until drawn.
    width: Cell<usize>,
    /// The first row on screen.
    scroll: Cell<usize>,
    /// The column up and down aim for across rows that are shorter.
    goal: Option<usize>,
    /// The first leave of a draft was refused; the next one discards it.
    discard: bool,
}

/// A draft this long, or of more than one line, takes a second leave to
/// discard: below it a leave closes at once, as a footer prompt does.
pub const DRAFT_CHARS: usize = 20;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EditResult {
    Changed,
    Unchanged,
    Submit,
    Cancel,
}

impl LineEditor {
    pub fn new(text: &str) -> Self {
        let chars: Vec<_> = text.chars().collect();
        let cursor = chars.len();
        Self {
            chars,
            cursor,
            area: None,
        }
    }

    /// A textarea: `breaks` lets the text hold line breaks; without them
    /// it still wraps, and a pasted break becomes a space.
    pub fn textarea(text: &str, breaks: bool) -> Self {
        let text = if breaks {
            text.to_owned()
        } else {
            flatten(text)
        };
        Self {
            area: Some(Area {
                breaks,
                ..Area::default()
            }),
            ..Self::new(&text)
        }
    }

    pub fn is_textarea(&self) -> bool {
        self.area.is_some()
    }

    pub fn keeps_breaks(&self) -> bool {
        self.area.as_ref().is_some_and(|area| area.breaks)
    }

    /// The first leave was refused and the next one discards the draft.
    pub fn discard_pending(&self) -> bool {
        self.area.as_ref().is_some_and(|area| area.discard)
    }

    /// Enough typed that leaving should ask first (see [`DRAFT_CHARS`]).
    pub fn has_draft(&self) -> bool {
        let text = self.text();
        text.chars().filter(|ch| !ch.is_whitespace()).count() >= DRAFT_CHARS
            || text.trim().contains('\n')
    }

    pub fn text(&self) -> String {
        self.chars.iter().collect()
    }

    pub fn paste(&mut self, text: &str) {
        if let Some(area) = &mut self.area {
            area.discard = false;
            area.goal = None;
            if area.breaks {
                return self.paste_multiline(text);
            }
            return self.paste_flat(&flatten(text));
        }
        self.paste_flat(text);
    }

    fn paste_flat(&mut self, text: &str) {
        // Bracketed paste may contain newlines and escape sequences. A footer
        // stays one line and pasting can never submit a command.
        let chars: Vec<_> = text.chars().filter(|ch| !ch.is_control()).collect();
        let count = chars.len();
        self.chars.splice(self.cursor..self.cursor, chars);
        self.cursor += count;
    }

    /// Paste that keeps line breaks, for free-text prompts such as `! c`
    /// (TS `printableMultiline`). Other control characters are dropped.
    pub fn paste_multiline(&mut self, text: &str) {
        let text = text.replace("\r\n", "\n").replace('\r', "\n");
        let chars: Vec<_> = text
            .chars()
            .filter(|ch| *ch == '\n' || !ch.is_control())
            .collect();
        let count = chars.len();
        self.chars.splice(self.cursor..self.cursor, chars);
        self.cursor += count;
    }

    fn word_left(&self) -> usize {
        let mut cursor = self.cursor;
        while cursor > 0 && separator(self.chars[cursor - 1]) {
            cursor -= 1;
        }
        while cursor > 0 && !separator(self.chars[cursor - 1]) {
            cursor -= 1;
        }
        cursor
    }

    fn word_right(&self) -> usize {
        let mut cursor = self.cursor;
        while cursor < self.chars.len() && !separator(self.chars[cursor]) {
            cursor += 1;
        }
        while cursor < self.chars.len() && separator(self.chars[cursor]) {
            cursor += 1;
        }
        cursor
    }

    pub fn input(&mut self, key: KeyEvent) -> EditResult {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        let alt = key.modifiers.contains(KeyModifiers::ALT);
        let shift = key.modifiers.contains(KeyModifiers::SHIFT);
        let draft = self.has_draft();
        let Some(area) = &mut self.area else {
            return self.line_input(key);
        };
        if key.code == KeyCode::Esc || (ctrl && key.code == KeyCode::Char('c')) {
            if area.discard || !draft {
                return EditResult::Cancel;
            }
            area.discard = true;
            return EditResult::Changed;
        }
        let was_armed = std::mem::take(&mut area.discard);
        let breaks = area.breaks;
        let goal = area.goal.take();
        let before = (self.cursor, self.chars.clone());
        let (start, end) = (self.line_start(), self.line_end());
        match key.code {
            KeyCode::Enter if shift || alt => {
                if breaks {
                    self.insert('\n');
                }
            }
            KeyCode::Char('j') if ctrl => {
                if breaks {
                    self.insert('\n');
                }
            }
            KeyCode::Enter => return EditResult::Submit,
            KeyCode::Up => self.vertical(false, goal),
            KeyCode::Down => self.vertical(true, goal),
            KeyCode::Home if ctrl => self.cursor = 0,
            KeyCode::End if ctrl => self.cursor = self.chars.len(),
            KeyCode::Home => self.cursor = start,
            KeyCode::End => self.cursor = end,
            KeyCode::Char('a') if ctrl => self.cursor = start,
            KeyCode::Char('e') if ctrl => self.cursor = end,
            // At a line's edge these take the line break, joining lines.
            KeyCode::Char('u') if ctrl => {
                let start = if start == self.cursor {
                    start.saturating_sub(1)
                } else {
                    start
                };
                self.chars.drain(start..self.cursor);
                self.cursor = start;
            }
            KeyCode::Char('k') if ctrl => {
                let end = if end == self.cursor {
                    (end + 1).min(self.chars.len())
                } else {
                    end
                };
                self.chars.drain(self.cursor..end);
            }
            // Clearing a textarea by holding Backspace must not close it.
            KeyCode::Backspace if self.chars.is_empty() => {}
            _ => return self.line_input(key).or_redraw(was_armed),
        }
        if before == (self.cursor, self.chars.clone()) {
            EditResult::Unchanged.or_redraw(was_armed)
        } else {
            EditResult::Changed
        }
    }

    fn insert(&mut self, ch: char) {
        self.chars.insert(self.cursor, ch);
        self.cursor += 1;
    }

    fn line_start(&self) -> usize {
        self.chars[..self.cursor]
            .iter()
            .rposition(|ch| *ch == '\n')
            .map_or(0, |at| at + 1)
    }

    fn line_end(&self) -> usize {
        self.chars[self.cursor..]
            .iter()
            .position(|ch| *ch == '\n')
            .map_or(self.chars.len(), |at| self.cursor + at)
    }

    /// Up or down one row as last drawn, aiming for `goal`, the column the
    /// first of a run of vertical moves started from. Past the first or
    /// last row it goes to the start or the end.
    fn vertical(&mut self, down: bool, goal: Option<usize>) {
        let width = self.area.as_ref().map_or(0, |area| area.width.get());
        let width = if width == 0 { usize::MAX / 2 } else { width };
        let rows = self.layout(width);
        let (row, column) = self.cursor_in(&rows);
        let goal = goal.unwrap_or(column);
        let target = if down {
            row + 1
        } else {
            match row.checked_sub(1) {
                Some(row) => row,
                None => {
                    self.cursor = 0;
                    return;
                }
            }
        };
        let Some(&(start, end)) = rows.get(target) else {
            self.cursor = self.chars.len();
            return;
        };
        // A wrapped row's end is the next row's start.
        let last = if self.line_edge(end) { end } else { end - 1 };
        let mut cursor = start;
        let mut cells = 0;
        while cursor < last {
            let next = cells + cell_width(self.chars[cursor]);
            if next > goal {
                break;
            }
            cells = next;
            cursor += 1;
        }
        self.cursor = cursor;
        if let Some(area) = &mut self.area {
            area.goal = Some(goal);
        }
    }

    fn line_edge(&self, at: usize) -> bool {
        at == self.chars.len() || self.chars[at] == '\n'
    }

    /// The rows the text wraps to in `width` cells, as character ranges
    /// without their line breaks. One cell is kept free so the cursor fits
    /// after a full row. Rows break after a space when one fits, else
    /// anywhere.
    fn layout(&self, width: usize) -> Vec<(usize, usize)> {
        let room = width.saturating_sub(1).max(1);
        let mut rows = Vec::new();
        let mut line = 0;
        loop {
            let line_end = self.chars[line..]
                .iter()
                .position(|ch| *ch == '\n')
                .map_or(self.chars.len(), |at| line + at);
            let mut start = line;
            loop {
                let mut end = start;
                let mut cells = 0;
                while end < line_end {
                    let next = cells + cell_width(self.chars[end]);
                    if next > room && end > start {
                        break;
                    }
                    cells = next;
                    end += 1;
                }
                if end >= line_end {
                    rows.push((start, line_end));
                    break;
                }
                let cut = (start + 1..=end)
                    .rev()
                    .find(|&at| self.chars[at - 1] == ' ')
                    .unwrap_or(end);
                rows.push((start, cut));
                start = cut;
            }
            if line_end == self.chars.len() {
                return rows;
            }
            line = line_end + 1;
        }
    }

    /// The cursor's row in `rows` and its column in cells.
    fn cursor_in(&self, rows: &[(usize, usize)]) -> (usize, usize) {
        let row = rows
            .iter()
            .position(|&(start, end)| {
                self.cursor >= start
                    && (self.cursor < end || (self.cursor == end && self.line_edge(end)))
            })
            .unwrap_or(rows.len().saturating_sub(1));
        let start = rows.get(row).map_or(0, |row| row.0);
        let column = self.chars[start..self.cursor]
            .iter()
            .map(|ch| cell_width(*ch))
            .sum();
        (row, column)
    }

    /// How many rows the text wraps to in `width` cells.
    pub fn row_count(&self, width: usize) -> usize {
        self.layout(width).len()
    }

    /// The rows a textarea `width` cells wide and `height` rows tall
    /// shows, scrolled so the cursor is on screen, and the cursor's row and
    /// column within them. Remembers the layout, so up and down move by
    /// these rows.
    pub fn view(&self, width: usize, height: usize) -> (Vec<String>, (u16, u16)) {
        let rows = self.layout(width);
        let (row, column) = self.cursor_in(&rows);
        let height = height.max(1);
        let mut scroll = self.area.as_ref().map_or(0, |area| area.scroll.get());
        scroll = scroll.min(rows.len().saturating_sub(height));
        if row < scroll {
            scroll = row;
        } else if row >= scroll + height {
            scroll = row + 1 - height;
        }
        if let Some(area) = &self.area {
            area.width.set(width);
            area.scroll.set(scroll);
        }
        let shown = rows[scroll..(scroll + height).min(rows.len())]
            .iter()
            .map(|&(start, end)| self.chars[start..end].iter().collect())
            .collect();
        (shown, ((row - scroll) as u16, column as u16))
    }

    fn line_input(&mut self, key: KeyEvent) -> EditResult {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        let alt = key.modifiers.contains(KeyModifiers::ALT);
        let before = (self.cursor, self.chars.clone());
        match key.code {
            KeyCode::Enter => return EditResult::Submit,
            KeyCode::Esc => return EditResult::Cancel,
            KeyCode::Char('c') if ctrl => return EditResult::Cancel,
            KeyCode::Home => self.cursor = 0,
            KeyCode::End => self.cursor = self.chars.len(),
            KeyCode::Char('a') if ctrl => self.cursor = 0,
            KeyCode::Char('e') if ctrl => self.cursor = self.chars.len(),
            KeyCode::Left if ctrl || alt => self.cursor = self.word_left(),
            KeyCode::Right if ctrl || alt => self.cursor = self.word_right(),
            KeyCode::Char('b') if alt => self.cursor = self.word_left(),
            KeyCode::Char('f') if alt => self.cursor = self.word_right(),
            KeyCode::Left => self.cursor = self.cursor.saturating_sub(1),
            KeyCode::Right => self.cursor = (self.cursor + 1).min(self.chars.len()),
            KeyCode::Char('u') if ctrl => {
                self.chars.drain(..self.cursor);
                self.cursor = 0;
            }
            KeyCode::Char('k') if ctrl => {
                self.chars.truncate(self.cursor);
            }
            KeyCode::Backspace if self.chars.is_empty() => return EditResult::Cancel,
            KeyCode::Char('w') if ctrl => {
                let start = self.word_left();
                self.chars.drain(start..self.cursor);
                self.cursor = start;
            }
            KeyCode::Char('d') if alt => {
                let end = self.word_right();
                self.chars.drain(self.cursor..end);
            }
            KeyCode::Backspace if alt || ctrl => {
                let start = self.word_left();
                self.chars.drain(start..self.cursor);
                self.cursor = start;
            }
            KeyCode::Backspace if self.cursor > 0 => {
                self.cursor -= 1;
                self.chars.remove(self.cursor);
            }
            KeyCode::Delete if self.cursor < self.chars.len() => {
                self.chars.remove(self.cursor);
            }
            KeyCode::Char(ch) if !ctrl && !alt && !ch.is_control() => {
                self.chars.insert(self.cursor, ch);
                self.cursor += 1;
            }
            _ => {}
        }
        if before == (self.cursor, self.chars.clone()) {
            EditResult::Unchanged
        } else {
            EditResult::Changed
        }
    }

    /// Visible text and cursor column; leaves one cell for a cursor at EOF.
    pub fn viewport(&self, width: usize) -> (String, u16) {
        if width == 0 {
            return (String::new(), 0);
        }
        let mut start = self.cursor;
        let mut column = 0;
        while start > 0 {
            let cells = shown(self.chars[start - 1]).width().unwrap_or(0);
            if column + cells >= width {
                break;
            }
            column += cells;
            start -= 1;
        }
        let mut cells = 0;
        let text = self.chars[start..]
            .iter()
            .map(|ch| shown(*ch))
            .take_while(|ch| {
                cells += ch.width().unwrap_or(0);
                cells <= width
            })
            .collect();
        (text, column as u16)
    }
}

impl EditResult {
    /// A key that edits nothing still redraws when it took back a pending
    /// discard, so the footer stops asking.
    fn or_redraw(self, redraw: bool) -> Self {
        if redraw && self == Self::Unchanged {
            Self::Changed
        } else {
            self
        }
    }
}

fn cell_width(ch: char) -> usize {
    ch.width().unwrap_or(0)
}

/// Line breaks as spaces, for a textarea that keeps none.
fn flatten(text: &str) -> String {
    text.replace("\r\n", " ").replace(['\r', '\n'], " ")
}

/// A pasted line break shows as one visible cell in the one-line footer.
fn shown(ch: char) -> char {
    if ch == '\n' { '↵' } else { ch }
}

fn separator(ch: char) -> bool {
    ch.is_whitespace() || matches!(ch, '-' | '_')
}

#[cfg(test)]
mod tests {
    use super::*;
    fn key(code: KeyCode, modifiers: KeyModifiers) -> KeyEvent {
        KeyEvent::new(code, modifiers)
    }

    #[test]
    fn unicode_edits_and_word_navigation_preserve_character_boundaries() {
        let mut editor = LineEditor::new("one-two_界面");
        editor.input(key(KeyCode::Left, KeyModifiers::ALT));
        editor.input(key(KeyCode::Delete, KeyModifiers::NONE));
        assert_eq!(editor.text(), "one-two_面");
        editor.input(key(KeyCode::Backspace, KeyModifiers::ALT));
        assert_eq!(editor.text(), "one-面");
        editor.input(key(KeyCode::Char('u'), KeyModifiers::CONTROL));
        assert_eq!(editor.text(), "面");
        editor.input(key(KeyCode::End, KeyModifiers::NONE));
        editor.input(key(KeyCode::Backspace, KeyModifiers::NONE));
        assert_eq!(
            editor.input(key(KeyCode::Backspace, KeyModifiers::NONE)),
            EditResult::Cancel
        );
    }

    #[test]
    fn long_wide_text_scrolls_cursor_into_view_and_paste_never_submits() {
        let mut editor = LineEditor::new("a界面b");
        assert_eq!(editor.viewport(4), ("面b".into(), 3));
        editor.paste("\nq\r\0");
        assert_eq!(editor.text(), "a界面bq");
        editor.input(key(KeyCode::Home, KeyModifiers::NONE));
        assert_eq!(editor.viewport(4), ("a界".into(), 0));
        assert_eq!(editor.viewport(0), (String::new(), 0));
    }

    #[test]
    fn multiline_paste_keeps_line_breaks_and_shows_them_as_one_cell() {
        let mut editor = LineEditor::default();
        editor.paste_multiline("one\r\ntwo\u{1b}\rthree");
        assert_eq!(editor.text(), "one\ntwo\nthree");
        assert_eq!(editor.viewport(40).0, "one↵two↵three");
    }

    fn typed(editor: &mut LineEditor, text: &str) {
        for ch in text.chars() {
            editor.input(key(KeyCode::Char(ch), KeyModifiers::NONE));
        }
    }

    #[test]
    fn a_textarea_wraps_at_spaces_and_up_and_down_keep_their_column() {
        let mut editor = LineEditor::textarea("alpha beta gamma\nde", true);
        // Ten cells wide, one kept for the cursor: rows break after a space.
        let (rows, cursor) = editor.view(10, 5);
        assert_eq!(rows, ["alpha ", "beta ", "gamma", "de"]);
        assert_eq!(cursor, (3, 2));
        editor.input(key(KeyCode::Up, KeyModifiers::NONE));
        assert_eq!(editor.view(10, 5).1, (2, 2));
        editor.input(key(KeyCode::End, KeyModifiers::NONE));
        assert_eq!(editor.view(10, 5).1, (2, 5));
        // From column 5 up to a five-cell row lands before its space, so
        // the cursor stays on that row; the goal column survives the
        // shorter row on the way.
        editor.input(key(KeyCode::Up, KeyModifiers::NONE));
        assert_eq!(editor.view(10, 5).1, (1, 4));
        editor.input(key(KeyCode::Up, KeyModifiers::NONE));
        assert_eq!(editor.view(10, 5).1, (0, 5));
        editor.input(key(KeyCode::Up, KeyModifiers::NONE));
        assert_eq!(editor.view(10, 5).1, (0, 0));
        // Two rows tall, the view follows the cursor down.
        editor.input(key(KeyCode::End, KeyModifiers::CONTROL));
        let (rows, cursor) = editor.view(10, 2);
        assert_eq!(rows, ["gamma", "de"]);
        assert_eq!(cursor, (1, 2));
    }

    #[test]
    fn a_textarea_takes_new_lines_from_their_keys_and_enter_submits() {
        let mut editor = LineEditor::textarea("", true);
        typed(&mut editor, "one");
        editor.input(key(KeyCode::Enter, KeyModifiers::SHIFT));
        typed(&mut editor, "two");
        editor.input(key(KeyCode::Enter, KeyModifiers::ALT));
        editor.input(key(KeyCode::Char('j'), KeyModifiers::CONTROL));
        typed(&mut editor, "three");
        assert_eq!(editor.text(), "one\ntwo\n\nthree");
        assert_eq!(
            editor.input(key(KeyCode::Enter, KeyModifiers::NONE)),
            EditResult::Submit
        );
        // A note keeps no breaks: the keys do nothing and a paste flattens.
        let mut note = LineEditor::textarea("a\nb", false);
        assert_eq!(note.text(), "a b");
        assert_eq!(
            note.input(key(KeyCode::Enter, KeyModifiers::SHIFT)),
            EditResult::Unchanged
        );
        note.paste("c\r\nd");
        assert_eq!(note.text(), "a bc d");
    }

    #[test]
    fn a_textarea_edits_by_line_and_word() {
        let mut editor = LineEditor::textarea("first line\nsecond word", true);
        editor.input(key(KeyCode::Home, KeyModifiers::NONE));
        assert_eq!(editor.view(40, 5).1, (1, 0));
        // At a line's start, Ctrl+U takes the break and joins the lines.
        editor.input(key(KeyCode::Char('u'), KeyModifiers::CONTROL));
        assert_eq!(editor.text(), "first linesecond word");
        editor.input(key(KeyCode::End, KeyModifiers::NONE));
        editor.input(key(KeyCode::Char('w'), KeyModifiers::CONTROL));
        assert_eq!(editor.text(), "first linesecond ");
        editor.input(key(KeyCode::Home, KeyModifiers::CONTROL));
        editor.input(key(KeyCode::Char('d'), KeyModifiers::ALT));
        assert_eq!(editor.text(), "linesecond ");
        editor.input(key(KeyCode::Char('k'), KeyModifiers::CONTROL));
        assert_eq!(editor.text(), "");
        // Holding Backspace on an empty textarea never closes it.
        assert_eq!(
            editor.input(key(KeyCode::Backspace, KeyModifiers::NONE)),
            EditResult::Unchanged
        );
    }

    /// A short draft leaves at once; a longer one, or one of several
    /// lines, asks once, and any other key takes the question back and
    /// is typed as usual.
    #[test]
    fn leaving_a_draft_asks_once_and_any_other_key_keeps_editing() {
        let esc = || key(KeyCode::Esc, KeyModifiers::NONE);
        let mut short = LineEditor::textarea("fix the typo", true);
        assert_eq!(short.input(esc()), EditResult::Cancel);
        let mut lines = LineEditor::textarea("one\ntwo", true);
        assert_eq!(lines.input(esc()), EditResult::Changed);
        assert!(lines.discard_pending());

        let mut draft = LineEditor::textarea("", true);
        typed(&mut draft, "please look at the restack");
        assert!(draft.has_draft());
        assert_eq!(draft.input(esc()), EditResult::Changed);
        assert!(draft.discard_pending());
        assert_eq!(
            draft.input(key(KeyCode::Char('!'), KeyModifiers::NONE)),
            EditResult::Changed
        );
        assert!(!draft.discard_pending());
        assert_eq!(draft.text(), "please look at the restack!");
        // A key that edits nothing still takes the question back.
        draft.input(esc());
        assert_eq!(
            draft.input(key(KeyCode::Right, KeyModifiers::NONE)),
            EditResult::Changed
        );
        assert!(!draft.discard_pending());
        assert_eq!(draft.input(esc()), EditResult::Changed);
        assert_eq!(
            draft.input(key(KeyCode::Char('c'), KeyModifiers::CONTROL)),
            EditResult::Cancel
        );
    }
}
