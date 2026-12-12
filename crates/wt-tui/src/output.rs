//! Prepared output only. Cursor and viewport updates never ask a source to read.
use std::sync::Arc;

use crate::{
    Model,
    feed_lines::{self, FeedEntry, FeedLayout},
    glyphs,
    render::text::truncate_end,
    theme,
};
use ratatui::text::{Line, Span};
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

#[derive(Default)]
pub(crate) struct OutputState {
    top: Option<usize>,
    last_top: usize,
    last_max: usize,
}

impl OutputState {
    pub fn reset(&mut self) {
        *self = Self::default();
    }
    pub fn mark_seen(&mut self) {
        self.top = None;
    }
    #[cfg(test)]
    pub fn is_scrolled(&self) -> bool {
        self.top.is_some()
    }
    pub fn scroll(&mut self, up: bool) {
        self.top = if up {
            Some(self.last_top.saturating_sub(3))
        } else {
            let next = self.last_top.saturating_add(3);
            (next < self.last_max).then_some(next)
        };
        // Several scrolls can share one frame; each starts where the last
        // one left the viewport, not where the last frame drew it.
        self.last_top = self.top.unwrap_or(self.last_max);
    }

    fn hint(&self) -> &'static str {
        if self.top.is_some() {
            " · scrolled"
        } else {
            ""
        }
    }

    fn viewport(&mut self, lines: usize, height: usize) -> usize {
        self.last_max = lines.saturating_sub(height);
        self.last_top = self.top.map_or(self.last_max, |top| top.min(self.last_max));
        self.last_top
    }
}

impl Model {
    #[cfg(test)]
    pub(crate) fn output_view(
        &mut self,
        height: usize,
        width: usize,
    ) -> (String, Vec<Line<'static>>) {
        self.output_view_ids(height, width, true)
    }

    /// The feed pane, with its ID column only when `ids`: the board drops
    /// it where the list does (`render::list::shows_ids`).
    pub(crate) fn output_view_ids(
        &mut self,
        height: usize,
        width: usize,
        ids: bool,
    ) -> (String, Vec<Line<'static>>) {
        // One cell of padding each side, as in the list.
        let width = width.saturating_sub(2).max(1);
        // Line ranges of attention entries.
        let mut entries: Vec<(usize, usize)> = Vec::new();
        let (title, mut lines) = {
            let seen_ms = self.board.attention_seen_ms;
            let board = Arc::clone(&self.board);
            let events = &board.attention;
            let rows = feed_lines::Rows::of(&board);
            let selected = self.selected_row().map(|row| row.key.clone());
            let shown = feed_lines::fold_repeats(events, |event| {
                feed_lines::fold_key(&event.event, &event.source, &event.text)
            });
            let layout = FeedLayout::new(
                width,
                events
                    .first()
                    .map(|event| self.display_time(event.at_ms))
                    .as_deref(),
                ids,
            );
            let mut lines = Vec::new();
            let mut marked = false;
            let mut fresh = 0;
            for (index, repeats) in shown {
                let event = &events[index];
                let seen = seen_ms > 0 && event.at_ms <= seen_ms;
                if seen_ms > 0 && !marked && !seen {
                    if !lines.is_empty() {
                        lines.push(layout.seen_rule(&self.seen_time(seen_ms)));
                    }
                    marked = true;
                }
                fresh += usize::from(!seen);
                let start = lines.len();
                let row = rows.row_for(&event.source, &event.event);
                lines.extend(layout.lines(&FeedEntry {
                    time: self.display_time(event.at_ms),
                    label: &event.source,
                    id: event.id,
                    row,
                    event: &event.event,
                    repeats,
                    seen,
                    selected: row.is_some_and(|row| selected.as_ref() == Some(&row.key)),
                }));
                entries.push((start, lines.len()));
            }
            if seen_ms > 0 && !marked && !events.is_empty() {
                lines.push(layout.seen_rule(&self.seen_time(seen_ms)));
            }
            if events.is_empty() {
                lines.push(Line::from(vec![
                    Span::raw(" "),
                    Span::styled(format!("{}  ", glyphs::CHECK_PASS), theme::fg(theme::OK)),
                    Span::styled("nothing needs you", theme::dim()),
                ]));
            }
            let title = if seen_ms > 0 && fresh > 0 {
                format!("attention · {fresh} new")
            } else {
                "attention".to_owned()
            };
            (title, lines)
        };
        // Trailing blank rows would sit under the last real line as if an
        // entry were missing.
        while lines.len() > 1
            && lines
                .last()
                .is_some_and(|line| line.spans.iter().all(|span| span.content.trim().is_empty()))
        {
            lines.pop();
        }
        let top = self.output.viewport(lines.len(), height);
        // Following the newest entries keeps the last row on the pane's last
        // row. When that cuts an entry at the top, its visible rows show the
        // entry from its head instead (time, source, then its text in order,
        // cut short on the last of them), so the top row always carries its
        // time, no words go missing between rows, and no blank rows are left
        // below. A one-row pane keeps the newest row itself, so the end of a
        // tall entry stays visible.
        if self.output.top.is_none()
            && height > 1
            && let Some(&(start, end)) = entries
                .iter()
                .find(|(start, end)| *start < top && top < *end)
        {
            let shown = end - top;
            let rows = lines[start..start + shown].to_vec();
            for (offset, row) in rows.into_iter().enumerate() {
                lines[top + offset] = row;
            }
            let mut head = lines[top + shown - 1].clone();
            if let Some(last) = head
                .spans
                .iter_mut()
                .rev()
                .find(|span| !span.content.trim().is_empty())
            {
                // Ellipsize within the row's own width: the rest of the
                // entry's text is cut, not continued below.
                let cells = last.content.width();
                let text = last.content.trim_end();
                let kept = truncate_end(text, cells.saturating_sub(1));
                last.content = format!("{}…", kept.trim_end_matches('…')).into();
            }
            lines[top + shown - 1] = head;
        }
        // Feed lines bring their own padding cell: it carries the mark of a
        // line about the selected worktree.
        (
            format!("{title}{}", self.output.hint()),
            lines.into_iter().skip(top).take(height).collect(),
        )
    }

    /// The watermark's time. `x` stamps it with the current instant, which
    /// the display-time overlay labels only once the service's board carries
    /// it; until then the rule's time stands blank rather than showing a UTC
    /// clock that the local label then replaces. A board with no labels at
    /// all keeps the UTC fallback.
    fn seen_time(&self, at_ms: u64) -> String {
        match self.board.local_times.get(&at_ms) {
            Some(label) => label.clone(),
            None if !self.board.local_times.is_empty() => String::new(),
            None => self.display_time(at_ms),
        }
    }

    fn display_time(&self, at_ms: u64) -> String {
        self.board
            .local_times
            .get(&at_ms)
            .cloned()
            .unwrap_or_else(|| format!("{}Z", utc_time_of_day(at_ms)))
    }
}

fn utc_time_of_day(at_ms: u64) -> String {
    let seconds = at_ms / 1_000 % 86_400;
    format!("{:02}:{:02}", seconds / 3_600, seconds / 60 % 60)
}

/// Word-wrap with a different width for the first line; words longer than
/// a line are hard-split.
pub(crate) fn wrap_hanging(text: &str, first: usize, rest: usize) -> Vec<String> {
    let mut lines = vec![String::new()];
    let mut used = 0;
    let limit = |lines: &Vec<String>| if lines.len() == 1 { first } else { rest };
    for word in text.split_whitespace() {
        let cells = word.width();
        if used > 0 && used + 1 + cells <= limit(&lines) {
            let line = lines.last_mut().expect("one line");
            line.push(' ');
            line.push_str(word);
            used += 1 + cells;
            continue;
        }
        if used > 0 {
            lines.push(String::new());
            used = 0;
        }
        for ch in word.chars() {
            let cell = UnicodeWidthChar::width(ch).unwrap_or(0);
            if used + cell > limit(&lines) && used > 0 {
                lines.push(String::new());
                used = 0;
            }
            lines.last_mut().expect("one line").push(ch);
            used += cell;
        }
    }
    lines
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Line text without the pane's one-cell left padding.
    fn text(line: &Line<'_>) -> String {
        let text: String = line
            .spans
            .iter()
            .map(|span| span.content.as_ref())
            .collect();
        text.strip_prefix(' ').unwrap_or(&text).to_owned()
    }

    #[test]
    fn an_empty_feed_says_so() {
        let mut model = Model::default();
        let (title, lines) = model.output_view(5, 60);
        assert_eq!(title, "attention");
        assert_eq!(
            text(&lines[0]),
            format!("{}  nothing needs you", glyphs::CHECK_PASS)
        );
        assert_eq!(lines[0].spans[1].style.fg, Some(theme::OK));
    }

    use std::sync::Arc;
    #[test]
    fn scrolling_stays_put_on_append_and_refollows_at_bottom() {
        let mut model = Model {
            board: Arc::new(crate::Board {
                attention: (0..20)
                    .map(|n| crate::AttentionLine::from_text(n, "test", "INFO", n.to_string()))
                    .collect(),
                ..Default::default()
            }),
            ..Default::default()
        };
        assert!(format!("{:?}", model.output_view(4, 40).1).contains("19"));
        model.output.scroll(true);
        assert!(format!("{:?}", model.output_view(4, 40).1[0]).contains("13"));
        Arc::make_mut(&mut model.board)
            .attention
            .push(crate::AttentionLine::from_text(20, "test", "INFO", "20"));
        assert!(format!("{:?}", model.output_view(4, 40).1[0]).contains("13"));
        model.output.scroll(false);
        model.output_view(4, 40);
        model.output.scroll(false);
        assert!(format!("{:?}", model.output_view(4, 40).1).contains("20"));
        assert!(model.output.top.is_none());
    }

    #[test]
    fn seen_watermark_dims_old_rows_and_keeps_a_timestamped_rule() {
        let mut model = Model {
            board: Arc::new(crate::Board {
                attention: vec![
                    crate::AttentionLine::from_text(1_000, "old", "INFO", "handled"),
                    crate::AttentionLine::from_text(3_000, "new", "INFO", "unread"),
                ],
                attention_seen_ms: 2_000,
                local_times: [
                    (1_000, "00:00:01".into()),
                    (2_000, "00:00:02".into()),
                    (3_000, "00:00:03".into()),
                ]
                .into_iter()
                .collect(),
                ..Default::default()
            }),
            ..Default::default()
        };
        let lines = model.output_view(5, 80).1;
        // The rule is a row of the table, with no blank row above it.
        assert_eq!(lines.len(), 3);
        let info = glyphs::NOTICE_INFO;
        assert_eq!(text(&lines[0]), format!("00:00:01 {info}    old  handled"));
        // A handled line is dim throughout, its glyph included.
        assert!(
            lines[0]
                .spans
                .iter()
                .skip(1)
                .all(|span| span.style.fg == Some(theme::FG_DIM))
        );
        assert!(
            text(&lines[1]).starts_with("00:00:02 ──── SEEN ──"),
            "{:?}",
            text(&lines[1])
        );
        assert_eq!(text(&lines[2]), format!("00:00:03 {info}    new  unread"));
        assert_eq!(lines[2].spans.last().unwrap().style.fg, Some(theme::FG_MID));
        assert_eq!(model.output_view(5, 80).0, "attention · 1 new");
    }

    #[test]
    fn unset_attention_watermark_does_not_render_a_seen_marker() {
        let mut model = Model {
            board: Arc::new(crate::Board {
                attention: vec![crate::AttentionLine::from_text(
                    1_000, "test", "INFO", "new",
                )],
                ..Default::default()
            }),
            ..Default::default()
        };
        let lines = model.output_view(5, 80).1;
        assert_eq!(lines.len(), 1);
        assert_eq!(
            text(&lines[0]),
            format!("00:00Z {}    test  new", glyphs::NOTICE_INFO)
        );
    }

    #[test]
    fn following_attention_fills_to_the_bottom_and_heads_a_cut_entry() {
        // A failure wraps; it is the entry that can be cut at the top.
        let line = |at_ms, text: &str| crate::AttentionLine::from_text(at_ms, "wt", "ERROR", text);
        let mut model = Model {
            board: Arc::new(crate::Board {
                attention: vec![
                    line(
                        60_000,
                        "first entry wraps across several rows of a narrow pane",
                    ),
                    line(120_000, "second"),
                ],
                ..Default::default()
            }),
            ..Default::default()
        };
        let whole: Vec<String> = model.output_view(20, 30).1.iter().map(text).collect();
        assert!(whole.len() > 3, "{whole:#?}");
        // The newest entry ends on the bottom row with nothing blank under
        // it, and the cut entry above shows its time and then its text in
        // order, cut short only where the pane runs out.
        let lines = model.output_view(3, 30).1;
        assert_eq!(lines.len(), 3);
        let top = text(&lines[0]);
        assert!(top.starts_with("00:01Z"), "{top:?}");
        assert_eq!(top, whole[0]);
        let cut = text(&lines[1]);
        assert!(cut.ends_with('…'), "{cut:?}");
        assert!(
            whole[1].starts_with(cut.trim_end_matches('…').trim_end()),
            "{cut:?} {whole:#?}"
        );
        assert!(
            text(&lines[2]).starts_with("00:02Z"),
            "{:?}",
            text(&lines[2])
        );
    }

    #[test]
    fn entries_in_one_minute_keep_their_order_and_the_seen_rule_between_them() {
        // Labels drop the seconds; the feed orders and marks by the instant.
        let line = |at_ms, text: &str| crate::AttentionLine::from_text(at_ms, "wt", "ERROR", text);
        let mut model = Model {
            board: Arc::new(crate::Board {
                attention: vec![line(1_000, "older"), line(59_000, "newer")],
                attention_seen_ms: 30_000,
                local_times: [(1_000, "09:00AM".into()), (59_000, "09:00AM".into())].into(),
                ..Default::default()
            }),
            ..Default::default()
        };
        let shown: Vec<String> = model.output_view(10, 80).1.iter().map(text).collect();
        assert_eq!(shown.len(), 3, "{shown:#?}");
        assert!(shown[0].contains("older"), "{shown:#?}");
        assert!(shown[1].contains("SEEN"), "{shown:#?}");
        assert!(shown[2].contains("newer"), "{shown:#?}");
        assert!(shown[2].starts_with("09:00AM"), "{shown:#?}");
    }

    /// `x` stamps the watermark with now, which has no local label until
    /// the service's board carries it. Before, pending and settled, the rule
    /// and every row keep their columns.
    #[test]
    fn marking_seen_moves_no_column_while_the_stamp_waits_for_its_label() {
        let line = |at_ms, text: &str| crate::AttentionLine::from_text(at_ms, "wt", "ERROR", text);
        let labels = |extra: &[(u64, &str)]| {
            [(1_000, "01:05AM"), (61_000, "12:05PM"), (30_000, "01:05AM")]
                .iter()
                .chain(extra)
                .map(|(at, label)| (*at, (*label).to_owned()))
                .collect()
        };
        let mut model = Model {
            board: Arc::new(crate::Board {
                attention: vec![line(1_000, "older"), line(61_000, "newer")],
                attention_seen_ms: 30_000,
                local_times: labels(&[]),
                ..Default::default()
            }),
            ..Default::default()
        };
        let columns = |model: &mut Model| -> Vec<(String, usize)> {
            model
                .output_view(10, 80)
                .1
                .iter()
                .map(|line| {
                    let row = text(line);
                    let at = ["SEEN", "older", "newer"]
                        .iter()
                        .find_map(|word| row.find(word))
                        .unwrap_or_default();
                    (
                        row[at..]
                            .split_whitespace()
                            .next()
                            .unwrap_or_default()
                            .to_owned(),
                        row[..at].width(),
                    )
                })
                .collect()
        };
        let before = columns(&mut model);
        assert_eq!(before[1].0, "SEEN", "{before:?}");
        // Pending: the optimistic watermark is now, not yet labelled.
        Arc::make_mut(&mut model.board).attention_seen_ms = 90_000;
        let pending = columns(&mut model);
        Arc::make_mut(&mut model.board).local_times = labels(&[(90_000, "12:06PM")]);
        let settled = columns(&mut model);
        assert_eq!(pending[2].0, "SEEN", "{pending:?}");
        for shown in [&pending, &settled] {
            let cells: Vec<usize> = shown.iter().map(|(_, cells)| *cells).collect();
            assert!(
                cells.iter().all(|cell| *cell == before[0].1),
                "{before:?} {shown:?}"
            );
        }
        let rule = |model: &mut Model| text(&model.output_view(10, 80).1[2]);
        assert!(rule(&mut model).starts_with("12:06PM"));
        Arc::make_mut(&mut model.board).local_times = labels(&[]);
        assert!(
            !rule(&mut model).contains('Z'),
            "an unlabelled stamp shows no UTC clock: {:?}",
            rule(&mut model)
        );
    }

    #[test]
    fn a_trailing_seen_rule_always_takes_the_bottom_row() {
        let line = |at_ms, text: &str| crate::AttentionLine::from_text(at_ms, "wt", "INFO", text);
        let first = "first entry wraps across several rows of a narrow pane";
        for second in ["second", "second entry also wraps onto a row"] {
            let mut model = Model {
                board: Arc::new(crate::Board {
                    attention: vec![line(1_000, first), line(2_000, second)],
                    attention_seen_ms: 2_000,
                    ..Default::default()
                }),
                ..Default::default()
            };
            for height in 3..8 {
                let lines = model.output_view(height, 30).1;
                // A feed that fits ends where it ends; one that overflows
                // fills the pane down to the rule.
                let fits = model.output_view(100, 30).1.len();
                assert_eq!(lines.len(), height.min(fits), "{second:?} at {height}");
                assert!(
                    text(lines.last().unwrap()).contains("SEEN ──"),
                    "{second:?} at {height}"
                );
            }
        }
    }

    #[test]
    fn scroll_offsets_count_wrapped_visual_lines() {
        let mut model = Model {
            board: Arc::new(crate::Board {
                attention: vec![crate::AttentionLine::from_text(
                    1,
                    "manager",
                    "ERROR",
                    "one two three four five six seven eight nine ten eleven twelve thirteen fourteen fifteen sixteen seventeen eighteen nineteen twenty twenty-one twenty-two twenty-three twenty-four twenty-five twenty-six twenty-seven twenty-eight twenty-nine thirty",
                )],
                ..Default::default()
            }),
            ..Default::default()
        };
        let (_, visible) = model.output_view(2, 24);
        assert!(text(&visible[1]).starts_with("  "));
        model.output.scroll(true);
        let (_, scrolled) = model.output_view(2, 24);
        assert!(text(&scrolled[0]).starts_with("  "));
        assert_ne!(text(&visible[0]), text(&scrolled[0]));
    }
}
