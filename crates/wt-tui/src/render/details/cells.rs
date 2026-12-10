//! Cell-accurate helpers: fitting, wrapping and dropping spans to a width.

use super::*;

/// `glyph  text` in one color; the glyph's slot is two cells (see `glyphs`).
/// An empty value: its dash stands where [`glyph_text`] starts its text,
/// so "issue —" lines up with "dev ⊘ not running" below it.
pub(super) fn no_value() -> Span<'static> {
    Span::styled("   —", theme::dim())
}

pub(super) fn glyph_text(glyph: &str, text: &str, color: ratatui::style::Color) -> Spans {
    vec![Span::styled(format!("{glyph}  {text}"), theme::fg(color))]
}

pub(super) fn spans_width(spans: &[Span<'_>]) -> usize {
    spans.iter().map(|span| span.content.width()).sum()
}

/// Clip spans to `width` cells, marking the cut with an ellipsis.
pub(super) fn fit_line(spans: Spans, width: usize) -> Line<'static> {
    if spans_width(&spans) <= width {
        return Line::from(spans);
    }
    let mut out = Vec::new();
    let mut used = 0;
    for span in spans {
        let cells = span.content.width();
        if used + cells < width {
            used += cells;
            out.push(span);
            continue;
        }
        // A span that exactly fills the row still has spans cut after it.
        let room = width - used;
        let text = if cells == room {
            truncate_end(&format!("{}{}", span.content, super::text::ELLIPSIS), room)
        } else {
            truncate_end(&span.content, room)
        };
        out.push(Span::styled(text, span.style));
        break;
    }
    Line::from(out)
}

/// `prefix` then `spans`, wrapped so that later lines start under the text
/// after the prefix.
pub(super) fn wrap_under(prefix: Spans, spans: Spans, width: usize) -> Vec<Line<'static>> {
    let indent = spans_width(&prefix);
    let mut prefix = Some(prefix);
    wrap_spans(spans, width.saturating_sub(indent).max(1))
        .into_iter()
        .map(|line| {
            let mut spans = prefix
                .take()
                .unwrap_or_else(|| vec![Span::raw(" ".repeat(indent))]);
            spans.extend(line.spans);
            Line::from(spans)
        })
        .collect()
}

/// Join `items` with dim ` · ` separators, wrapping only between items: a
/// line never starts with a separator, and later lines start under the
/// first item's text, past its glyph. An item wider than a whole line
/// wraps at its own spaces.
pub(super) fn wrap_items(items: Vec<Spans>, width: usize) -> Vec<Line<'static>> {
    const SEPARATOR: &str = " · ";
    let hang = items
        .first()
        .and_then(|item| item.first().filter(|_| item.len() > 1))
        .map_or(0, |glyph| glyph.content.width());
    let mut lines: Vec<Line<'static>> = Vec::new();
    let mut current: Spans = Vec::new();
    let mut used = 0;
    // Whether `current` holds an item, not only its indent.
    let mut said = false;
    for item in items {
        let cells = spans_width(&item);
        if said && used + SEPARATOR.width() + cells <= width {
            current.push(Span::styled(SEPARATOR, theme::dim()));
            used += SEPARATOR.width();
        } else if said {
            lines.push(Line::from(std::mem::take(&mut current)));
            current.push(Span::raw(" ".repeat(hang)));
            used = hang;
        }
        if used + cells <= width {
            current.extend(item);
            used += cells;
        } else {
            let mut wrapped = wrap_under(std::mem::take(&mut current), item, width);
            let last = wrapped.pop().unwrap_or_default();
            lines.extend(wrapped);
            used = last.width();
            current = last.spans;
        }
        said = true;
    }
    if said {
        lines.push(Line::from(current));
    }
    lines
}

/// Wrap a styled line at span boundaries and spaces.
pub(crate) fn wrap_spans(spans: Spans, width: usize) -> Vec<Line<'static>> {
    if spans_width(&spans) <= width {
        return vec![Line::from(spans)];
    }
    // Words break only at spaces; adjacent spans with none between them
    // (a glyph and its count) stay one word.
    let mut words: Vec<(bool, Spans)> = Vec::new();
    for span in spans {
        for (index, word) in span.content.split(' ').enumerate() {
            if index > 0 || words.is_empty() {
                words.push((index > 0, Vec::new()));
            }
            if !word.is_empty()
                && let Some((_, fragments)) = words.last_mut()
            {
                fragments.push(Span::styled(word.to_owned(), span.style));
            }
        }
    }
    let mut lines = Vec::new();
    let mut current: Spans = Vec::new();
    let mut used = 0;
    for (spaced, fragments) in words {
        let cells = spans_width(&fragments) + usize::from(spaced);
        if used + cells > width && used > 0 {
            lines.push(Line::from(std::mem::take(&mut current)));
            used = 0;
        } else if spaced && used > 0 {
            current.push(Span::raw(" "));
            used += 1;
        }
        for fragment in fragments {
            let room = width.saturating_sub(used);
            let text = truncate_end(&fragment.content, room);
            used += text.width();
            current.push(Span::styled(text, fragment.style));
        }
    }
    if !current.is_empty() {
        lines.push(Line::from(current));
    }
    lines
}

/// One `·`-separated piece of a dense line: modes from most verbose to most
/// compact, dropped entirely after the last.
pub(super) struct Segment {
    tier: u8,
    modes: Vec<Spans>,
    mode: usize,
}

impl Segment {
    pub(super) fn new(tier: u8, modes: Vec<Spans>) -> Self {
        Self {
            tier,
            modes,
            mode: 0,
        }
    }

    fn width(&self) -> usize {
        self.modes
            .get(self.mode)
            .map_or(0, |mode| spans_width(mode))
    }

    fn dropped(&self) -> bool {
        self.mode >= self.modes.len()
    }
}

/// Step down the least important segment (highest tier, then widest) until
/// the joined line fits, so a narrow pane loses ages before sync counts.
pub(super) fn fit_segments(mut segments: Vec<Segment>, width: usize) -> Spans {
    loop {
        let alive = segments.iter().filter(|segment| !segment.dropped()).count();
        let total =
            segments.iter().map(Segment::width).sum::<usize>() + 3 * alive.saturating_sub(1);
        if total <= width {
            break;
        }
        let Some(victim) = segments
            .iter_mut()
            .filter(|segment| !segment.dropped() && segment.tier > 1)
            .max_by_key(|segment| (segment.tier, segment.width()))
        else {
            break;
        };
        victim.mode += 1;
    }
    let mut spans = Vec::new();
    for segment in segments.into_iter().filter(|segment| !segment.dropped()) {
        if !spans.is_empty() {
            spans.push(Span::styled(" · ", theme::dim()));
        }
        let mode = segment.mode;
        spans.extend(segment.modes.into_iter().nth(mode).unwrap_or_default());
    }
    spans
}

#[cfg(test)]
#[path = "cells_tests.rs"]
mod tests;
