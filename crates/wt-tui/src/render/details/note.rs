//! Structured note text: labelled sections, verify steps and links, as a
//! ready note, an escalation or an owed item writes them.

use super::*;

/// Labels recognized in a structured note or owed text: a ready note's and
/// an escalation's. A label must be followed by a colon; `OPS` only as
/// `OPS: none`.
const NOTE_LABELS: [&str; 7] = [
    "IF WRONG",
    "UNTESTED",
    "REVERT",
    "OPS",
    "ASK",
    "RECOMMEND",
    "WHY",
];

/// Fewest cells a note section's body needs beside its label.
const NOTE_BODY_MIN_CELLS: usize = 8;

/// Labelled parts after `prefix` on every line, each body hanging under
/// one gutter. The unlabelled lead keeps its author's lines: the first in
/// `lead.0`, the rest in `lead.1`. `accent` colours the `ASK` label.
pub(super) fn part_lines(
    sections: Vec<(Option<&'static str>, String)>,
    prefix: &Span<'static>,
    accent: ratatui::style::Color,
    lead: (ratatui::style::Color, ratatui::style::Color),
    width: usize,
) -> Vec<Line<'static>> {
    let gutter = sections
        .iter()
        .filter_map(|(label, _)| label.map(str::width))
        .max()
        .map_or(0, |widest| widest + 2);
    let inner = width.saturating_sub(prefix.content.width()).max(1);
    // A pane too narrow for the gutter gives each label its own line.
    let stacked = inner < gutter + NOTE_BODY_MIN_CELLS;
    let mut lines = Vec::new();
    for (label, body) in sections {
        let indent = match label {
            Some(_) if stacked => 2,
            Some(_) => gutter,
            None => 0,
        };
        let body_color = match label {
            Some("REVERT") => {
                let head = body.trim().to_ascii_lowercase();
                if head.starts_with("safe") {
                    theme::OK
                } else if head.starts_with("no:") || head.starts_with("no ") {
                    theme::ERR
                } else {
                    theme::FG_MID
                }
            }
            Some("OPS") => theme::FG_DIM,
            Some("ASK") => theme::FG,
            _ => theme::FG_MID,
        };
        let label_color = match label {
            Some("UNTESTED") => theme::WARN,
            Some("ASK") => accent,
            _ => theme::FG_DIM,
        };
        if let (Some(label), true) = (label, stacked) {
            lines.push(Line::from(vec![
                prefix.clone(),
                Span::styled(truncate_end(label, inner), theme::fg(label_color)),
            ]));
        }
        // A lead of one paragraph is a prompt: its first sentence says
        // what it is, and the rest recedes behind it.
        let single =
            label.is_none() && body.lines().filter(|text| !text.trim().is_empty()).count() == 1;
        let mut paragraph = 0;
        for (number, text) in body.split('\n').enumerate() {
            let text = text.trim();
            if label.is_none() && text.is_empty() {
                continue;
            }
            let (color, rest) = match label {
                Some(_) => (body_color, body_color),
                None if paragraph == 0 && single => (lead.0, lead.1),
                None if paragraph == 0 => (lead.0, lead.0),
                None => (lead.1, lead.1),
            };
            let head = if color == rest {
                text.len()
            } else {
                first_sentence(text)
            };
            paragraph += 1;
            let urls = url_ranges(text);
            let mut from = 0;
            for (index, line) in wrap(text, inner.saturating_sub(indent).max(1))
                .into_iter()
                .enumerate()
            {
                let lead = match label {
                    Some(label) if number == 0 && index == 0 && !stacked => {
                        Span::styled(format!("{label:<gutter$}"), theme::fg(label_color))
                    }
                    _ => Span::raw(" ".repeat(indent)),
                };
                // Where this line sits in the paragraph says how much of it
                // the first sentence covers.
                let start = text[from..].find(line.as_str()).map(|at| from + at);
                if let Some(start) = start {
                    from = start + line.len();
                }
                let cut = start.map_or(0, |start| head.saturating_sub(start).min(line.len()));
                let cut = if line.is_char_boundary(cut) { cut } else { 0 };
                let at = start.unwrap_or(text.len());
                let mut spans = vec![prefix.clone(), lead];
                spans.extend(linked_at(&line[..cut], at, &urls, theme::fg(color)));
                spans.extend(linked_at(&line[cut..], at + cut, &urls, theme::fg(rest)));
                spans.retain(|span| !span.content.is_empty());
                lines.push(Line::from(spans));
            }
        }
    }
    lines
}

/// Byte ranges of the web addresses in `text`, without the punctuation
/// that ends a sentence around them.
pub(super) fn url_ranges(text: &str) -> Vec<std::ops::Range<usize>> {
    let mut ranges = Vec::new();
    let mut at = 0;
    for word in text.split(' ') {
        let url = word.trim_end_matches(['.', ',', ';', ':', ')', '\'', '"']);
        if url.starts_with("https://") || url.starts_with("http://") {
            ranges.push(at..at + url.len());
        }
        at += word.len() + 1;
    }
    ranges
}

/// `line`, which starts at byte `at` of the text `urls` was found in, in
/// `style` with the parts of web addresses underlined in the link colour.
/// A web address too long for one line is hard-split by `wrap`; each line
/// it spans underlines its own part, and [`render`] joins the parts into
/// one clickable link.
pub(super) fn linked_at(
    line: &str,
    at: usize,
    urls: &[std::ops::Range<usize>],
    style: Style,
) -> Spans {
    let end = at + line.len();
    let mut spans: Spans = Vec::new();
    let mut from = at;
    for url in urls.iter().filter(|url| url.start < end && url.end > at) {
        let (start, stop) = (url.start.max(at), url.end.min(end));
        if start > from {
            spans.push(Span::styled(line[from - at..start - at].to_owned(), style));
        }
        spans.push(Span::styled(
            line[start - at..stop - at].to_owned(),
            link_style(),
        ));
        from = stop;
    }
    if from < end || spans.is_empty() {
        spans.push(Span::styled(line[from - at..].to_owned(), style));
    }
    spans
}

/// Where the first sentence of `text` ends, when another follows it: at a
/// `. ` before a capital or a digit, so `e.g. this` reads on.
fn first_sentence(text: &str) -> usize {
    text.match_indices(". ")
        .map(|(at, _)| at + 1)
        .find(|end| {
            text[*end..]
                .trim_start()
                .starts_with(|c: char| c.is_uppercase() || c.is_ascii_digit())
        })
        .unwrap_or(text.len())
}

pub(super) fn link_style() -> Style {
    theme::fg(theme::INFO).add_modifier(Modifier::UNDERLINED)
}

/// Split a note at `IF WRONG:`, `UNTESTED:`, `REVERT:`, `OPS: none`, `ASK:`,
/// `RECOMMEND:` and `WHY:`, where the label starts a word and is followed
/// by whitespace. Text before
/// the first label is the unlabeled lead. What a worktree owes is tracked
/// in its owed list, so any other `OPS` text is prose like the rest.
pub(crate) fn split_note_sections(note: &str) -> Vec<(Option<&'static str>, String)> {
    let note = note.trim();
    let mut cuts = Vec::new();
    for (index, _) in note.char_indices() {
        let starts_word = index == 0 || note[..index].ends_with(char::is_whitespace);
        if !starts_word {
            continue;
        }
        for label in NOTE_LABELS {
            let rest = &note[index..];
            if let Some(after) = rest.strip_prefix(label).and_then(|r| r.strip_prefix(':'))
                && after.starts_with(char::is_whitespace)
                && (label != "OPS" || after.trim_start().to_ascii_lowercase().starts_with("none"))
            {
                cuts.push((index, label));
            }
        }
    }
    let mut sections = Vec::new();
    let lead_end = cuts.first().map_or(note.len(), |(index, _)| *index);
    if !note[..lead_end].trim().is_empty() {
        sections.push((None, note[..lead_end].trim().to_owned()));
    }
    for (position, (start, label)) in cuts.iter().enumerate() {
        let end = cuts
            .get(position + 1)
            .map_or(note.len(), |(index, _)| *index);
        let body = note[start + label.len() + 1..end].trim();
        sections.push((Some(*label), body.to_owned()));
    }
    sections
}

/// Split verification text into a preamble and numbered steps. Steps are
/// `1.`, `2.`, ... in sequence (after a `STEPS:` marker when present), so a
/// stray number in prose does not start a step.
pub(super) fn parse_verify_steps(text: &str) -> (String, Vec<String>) {
    let text = text.trim();
    let (before, region) = match find_word(text, "STEPS:") {
        Some(index) => (
            text[..index].trim(),
            text[index + "STEPS:".len()..].trim_start(),
        ),
        None => ("", text),
    };
    let mut offsets = Vec::new();
    let mut want = 1u32;
    let bytes = region.as_bytes();
    let mut index = 0;
    while index < bytes.len() {
        let boundary = index == 0 || bytes[index - 1].is_ascii_whitespace();
        if boundary && bytes[index].is_ascii_digit() {
            let mut end = index;
            while end < bytes.len() && end - index < 2 && bytes[end].is_ascii_digit() {
                end += 1;
            }
            let dotted = bytes.get(end) == Some(&b'.')
                && bytes.get(end + 1).is_some_and(u8::is_ascii_whitespace);
            // `fewer than 3. 3. Switch`: a number ending the previous step's
            // sentence is not the marker that follows it.
            if dotted
                && region[index..end].parse::<u32>() == Ok(want)
                && !region[end + 1..]
                    .trim_start()
                    .strip_prefix(&region[index..=end])
                    .is_some_and(|rest| rest.starts_with(char::is_whitespace))
            {
                offsets.push(index);
                want += 1;
                index = end + 1;
                continue;
            }
        }
        index += 1;
    }
    if offsets.is_empty() {
        return (text.to_owned(), Vec::new());
    }
    let steps = offsets
        .iter()
        .enumerate()
        .map(|(position, start)| {
            let end = offsets.get(position + 1).copied().unwrap_or(region.len());
            let step = &region[*start..end];
            step.trim_start_matches(|c: char| c.is_ascii_digit())
                .trim_start_matches('.')
                .trim()
                .to_owned()
        })
        .collect();
    let preamble = if before.is_empty() {
        region[..offsets[0]].trim()
    } else {
        before
    };
    (preamble.to_owned(), steps)
}

fn find_word(text: &str, word: &str) -> Option<usize> {
    text.match_indices(word)
        .map(|(index, _)| index)
        .find(|index| {
            *index == 0
                || text[..*index]
                    .chars()
                    .next_back()
                    .is_some_and(|c| !c.is_alphanumeric())
        })
}

#[cfg(test)]
#[path = "note_tests.rs"]
mod tests;
