//! A decision ([`crate::model::Decision`]) as text: what is asked, and under
//! it the numbered choices, which never scroll. The details pane and the
//! overlay draw the same two parts.
//!
//! Nothing is cut without a word: a body longer than its room says how many
//! lines are below, and characters a terminal would hide are written out.

use ratatui::{
    Frame,
    layout::Rect,
    style::{Color, Style},
    text::{Line, Span},
    widgets::Paragraph,
};
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};
use wt_core::prompt::{
    Choice, ChoiceDoes, DetailLine, DetailMark, OpenPrompt, PromptBody, Question,
};

use super::{
    details::note_text,
    overlays::{Modal, hint, scrollbar},
    text::{age, now_ms, truncate_end, wrap},
};
use crate::{
    Model, SessionTarget, badges, glyphs,
    model::{Decision, DecisionId, DecisionKind, DecisionPrompt, Draft, Place, picked_words},
    theme,
};

/// Rows of what is asked that must show beside the choices, or all of it
/// when it is shorter.
const BODY_MIN: usize = 4;
/// Cells a choice's number and its gap take.
const NUMBER: usize = 3;
/// Text cells the overlay asks for.
const MODAL_WIDTH: usize = 100;

pub(super) const COLOR: Color = theme::SESSION_NEEDS;

/// Whether `width` by `height` cells show the decision's choices whole and
/// enough of what is asked.
pub(crate) fn fits(model: &Model, decision: &Decision, width: usize, height: usize) -> bool {
    let body = match decision.kind {
        DecisionKind::Prompt { .. } => body(model, decision, width).len().min(BODY_MIN),
        DecisionKind::Ask { .. } => BODY_MIN,
    };
    body + 1 + choices(model, decision, width).len() <= height
}

/// The glyph that says what kind of answer is wanted.
fn glyph(decision: &Decision) -> &'static str {
    match &decision.kind {
        DecisionKind::Prompt { prompt, .. } if prompt.is_question() => glyphs::ASK_QUESTION,
        DecisionKind::Prompt { .. } => glyphs::ASK_APPROVAL,
        DecisionKind::Ask { .. } => glyphs::HAND,
    }
}

/// What is asked for, in two or three words.
fn kind(prompt: &OpenPrompt, draft: &Draft) -> Vec<String> {
    match &prompt.body {
        PromptBody::Questions { questions } if questions.len() > 1 => {
            let at = (draft.done.len() + 1).min(questions.len());
            vec![format!("question {at} of {}", questions.len())]
        }
        PromptBody::Questions { .. } => vec!["question".into()],
        PromptBody::Permission { .. } => vec!["permission".into(), visible(&prompt.tool)],
        PromptBody::Plan { .. } => vec!["plan to approve".into()],
    }
}

/// The line that stands in the details pane for a decision it has no room
/// for.
pub(super) fn pointer(decision: &Decision, width: usize) -> Vec<Line<'static>> {
    let what = match &decision.kind {
        DecisionKind::Prompt { prompt, .. } => kind(prompt, &Draft::default()).join(" · "),
        DecisionKind::Ask { .. } => "waits on your answer".into(),
    };
    let mut lines: Vec<Line<'static>> =
        wrap(&format!("{} {what} · V shows it", glyph(decision)), width)
            .into_iter()
            .map(|line| Line::styled(line, theme::bold(COLOR)))
            .collect();
    lines.push(Line::default());
    lines
}

/// What is asked, wrapped to `width`.
pub(super) fn body(model: &Model, decision: &Decision, width: usize) -> Vec<Line<'static>> {
    let (prompt, open) = match &decision.kind {
        DecisionKind::Prompt { prompt, open } => (prompt, *open),
        DecisionKind::Ask { note, .. } => return note_text(note, width),
    };
    let draft = model.decisions.draft(&decision.id);
    let mut head = kind(prompt, &draft);
    if let Some(agent) = &prompt.agent {
        head.push(format!("subagent {}", visible(agent)));
    }
    let mut rest = vec![format!(
        "{} ago",
        age(u64::try_from(prompt.asked_at).unwrap_or(0), now_ms())
    )];
    if open > 1 {
        rest.push(format!("1 of {open} open here"));
    }
    let mut lines = vec![Line::from(vec![
        Span::styled(format!("{} ", glyph(decision)), theme::fg(COLOR)),
        Span::styled(head.join(" · "), theme::bold(COLOR)),
        Span::styled(format!(" · {}", rest.join(" · ")), theme::dim()),
    ])];
    match &prompt.body {
        PromptBody::Questions { questions } => {
            for (question, answer) in questions.iter().zip(&draft.done) {
                let said = format!("{}: {}", question.header, picked_words(question, answer));
                push_text(&mut lines, &said, "✓ ", theme::dim(), width);
            }
            // None when the form is not one wt knows.
            if let Some(question) = questions.get(draft.done.len()) {
                question_body(&mut lines, question, width);
            }
        }
        PromptBody::Permission {
            about,
            detail,
            asks,
            ..
        } => {
            if let Some(about) = about {
                push_text(&mut lines, about, "", theme::fg(theme::FG_MID), width);
            }
            lines.push(Line::default());
            for line in detail {
                push_detail(&mut lines, line, width);
            }
            if !asks.is_empty() {
                lines.push(Line::default());
            }
            for ask in asks {
                // The question itself is routine; anything else Claude Code
                // says there is why it asks.
                let style = if ask.ends_with('?') {
                    theme::FG
                } else {
                    theme::WARN
                };
                push_text(&mut lines, ask, "", theme::fg(style), width);
            }
        }
        PromptBody::Plan { plan, .. } => {
            lines.push(Line::default());
            for line in plan.lines() {
                let style = if line.starts_with('#') {
                    theme::bold(theme::FG_BRIGHT)
                } else {
                    theme::fg(theme::FG)
                };
                push_text(&mut lines, line, "", style, width);
            }
        }
    }
    lines
}

fn question_body(lines: &mut Vec<Line<'static>>, question: &Question, width: usize) {
    lines.push(Line::default());
    push_text(
        lines,
        &question.text,
        "",
        theme::bold(theme::FG_BRIGHT),
        width,
    );
    for option in &question.options {
        let Some(preview) = &option.preview else {
            continue;
        };
        lines.push(Line::default());
        push_text(lines, &option.label, "", theme::dim(), width);
        for line in preview.lines() {
            push_detail(
                lines,
                &DetailLine {
                    mark: DetailMark::Plain,
                    text: line.to_owned(),
                },
                width,
            );
        }
    }
}

/// The choices with their digits, or what became of the answer.
pub(super) fn choices(model: &Model, decision: &Decision, width: usize) -> Vec<Line<'static>> {
    let mut lines = Vec::new();
    if let Some(sent) = model.decisions.sent(&decision.id) {
        let said = sent.said.lines().next().unwrap_or_default();
        if sent.uncertain {
            push_text(
                &mut lines,
                &format!("wt cannot tell whether your answer arrived: {said}"),
                "",
                theme::fg(theme::WARN),
                width,
            );
            lines.push(keys(&[
                ("enter", "look in the session"),
                ("esc", "answer again"),
            ]));
        } else {
            push_text(&mut lines, said, "sent: ", theme::fg(theme::OK), width);
        }
        return lines;
    }
    let mut hints = vec![("enter", "open the session")];
    match &decision.kind {
        DecisionKind::Ask { recommend, .. } => {
            let mut number = 1;
            if let Some(recommend) = recommend {
                // Whole, since the note above may have it out of view.
                let label = format!("Do what you recommend: {recommend}");
                push_choice(&mut lines, "1", &label, "", None, width);
                number = 2;
            }
            push_choice(
                &mut lines,
                &number.to_string(),
                "Answer in my own words…",
                "",
                None,
                width,
            );
        }
        DecisionKind::Prompt { prompt, .. } => {
            if let Some(why) = &prompt.open_only {
                for choice in prompt.choices() {
                    push_text(&mut lines, &choice.label, "·  ", theme::dim(), width);
                }
                push_text(&mut lines, why, "", theme::fg(theme::WARN), width);
                lines.push(keys(&[("enter", "answer in the session")]));
                return lines;
            }
            match &prompt.body {
                PromptBody::Questions { questions } => {
                    let draft = model.decisions.draft(&decision.id);
                    if let Some(question) = questions.get(draft.done.len()) {
                        let last = draft.done.len() + 1 == questions.len();
                        option_lines(&mut lines, question, &draft, last, width);
                    }
                    if draft != Draft::default() {
                        hints.push(("esc", "start over"));
                    }
                }
                PromptBody::Permission { choices, .. } | PromptBody::Plan { choices, .. } => {
                    for (index, choice) in choices.iter().enumerate() {
                        let (number, label) = match choice.does {
                            ChoiceDoes::Send => ((index + 1).to_string(), choice.label.clone()),
                            ChoiceDoes::Write => {
                                ((index + 1).to_string(), format!("{}…", choice.label))
                            }
                            ChoiceDoes::Open => {
                                ("·".into(), format!("{} (in the session)", choice.label))
                            }
                        };
                        push_label(&mut lines, &number, &label, None, reach(choice), width);
                    }
                }
            }
        }
    }
    lines.push(keys(&hints));
    lines
}

fn option_lines(
    lines: &mut Vec<Line<'static>>,
    question: &Question,
    draft: &Draft,
    last: bool,
    width: usize,
) {
    let ticked = |on: bool| question.multi.then_some(on);
    for (index, option) in question.options.iter().enumerate() {
        push_choice(
            lines,
            &(index + 1).to_string(),
            &option.label,
            &option.description,
            ticked(draft.picked.options.contains(&index)),
            width,
        );
    }
    let own = draft.picked.own.as_deref();
    push_choice(
        lines,
        &(question.options.len() + 1).to_string(),
        "Type something else…",
        own.unwrap_or_default(),
        ticked(own.is_some()),
        width,
    );
    if question.multi {
        let done = match (last, draft.done.is_empty()) {
            (true, true) => "Send",
            (true, false) => "Send all answers",
            (false, _) => "Next question",
        };
        push_choice(lines, "0", done, "", None, width);
    }
}

fn push_choice(
    lines: &mut Vec<Line<'static>>,
    number: &str,
    label: &str,
    description: &str,
    ticked: Option<bool>,
    width: usize,
) {
    push_label(lines, number, label, ticked, theme::FG_BRIGHT, width);
    if !description.is_empty() {
        let lead = " ".repeat(NUMBER + tick(ticked).len());
        push_text(lines, description, &lead, theme::fg(theme::FG_MID), width);
    }
}

fn tick(ticked: Option<bool>) -> &'static str {
    match ticked {
        Some(true) => "[x] ",
        Some(false) => "[ ] ",
        None => "",
    }
}

/// A "Yes" that also answers prompts not asked yet stands out from the one
/// that answers this prompt alone.
fn reach(choice: &Choice) -> Color {
    if choice.label.starts_with("Yes, and ") {
        theme::WARN
    } else {
        theme::FG_BRIGHT
    }
}

fn push_label(
    lines: &mut Vec<Line<'static>>,
    number: &str,
    label: &str,
    ticked: Option<bool>,
    color: Color,
    width: usize,
) {
    let mark = tick(ticked);
    let indent = NUMBER + mark.len();
    let room = width.saturating_sub(indent).max(1);
    // Claude Code's key for it, which is another key on the board.
    let label = label.trim_end_matches(" (shift+tab)");
    for (index, text) in wrap(&visible(label), room).into_iter().enumerate() {
        let mut spans = if index == 0 {
            vec![
                Span::styled(
                    format!("{number:<NUMBER$}"),
                    theme::bold(if number == "·" {
                        theme::FG_DIM
                    } else {
                        theme::ACCENT
                    }),
                ),
                Span::styled(
                    mark,
                    theme::fg(if ticked == Some(true) {
                        theme::OK
                    } else {
                        theme::FG_DIM
                    }),
                ),
            ]
        } else {
            vec![Span::raw(" ".repeat(indent))]
        };
        spans.push(Span::styled(text, theme::fg(color)));
        lines.push(Line::from(spans));
    }
}

fn keys(hints: &[(&str, &str)]) -> Line<'static> {
    let mut spans = Vec::new();
    for (key, label) in hints {
        if !spans.is_empty() {
            spans.push(Span::styled(" · ", theme::dim()));
        }
        spans.push(Span::styled((*key).to_owned(), theme::bold(theme::ACCENT)));
        spans.push(Span::styled(format!(" {label}"), theme::dim()));
    }
    Line::from(spans)
}

/// The row between what is asked and the choices: a plain rule, or how much
/// of it is below.
pub(super) fn rule(below: usize, full: bool, width: usize) -> Line<'static> {
    if below == 0 {
        return Line::styled("─".repeat(width), theme::fg(theme::BORDER));
    }
    let more = if below == 1 { "line" } else { "lines" };
    let mut text = format!("── {below} more {more} below · ctrl+j scrolls");
    if !full {
        text.push_str(" · V shows more");
    }
    text.push(' ');
    let fill = width.saturating_sub(text.width());
    text.push_str(&"─".repeat(fill));
    Line::styled(truncate_end(&text, width), theme::fg(theme::WARN))
}

/// Prose, wrapped at words, with `lead` before its first row and as many
/// blanks before the others.
fn push_text(lines: &mut Vec<Line<'static>>, text: &str, lead: &str, style: Style, width: usize) {
    let indent = lead.width();
    let room = width.saturating_sub(indent).max(1);
    let mut first = true;
    for paragraph in text.lines() {
        for row in wrap(&visible(paragraph), room) {
            let lead = if std::mem::take(&mut first) {
                lead.to_owned()
            } else {
                " ".repeat(indent)
            };
            lines.push(Line::from(vec![
                Span::styled(lead, style),
                Span::styled(row, style),
            ]));
        }
    }
}

/// A line of a command, a diff or arguments: every character of it, with a
/// mark on the rows it continues on, since a line break means something to a
/// shell.
fn push_detail(lines: &mut Vec<Line<'static>>, detail: &DetailLine, width: usize) {
    let (mark, style) = match detail.mark {
        DetailMark::Plain => ("  ", theme::fg(theme::FG_BRIGHT)),
        DetailMark::Added => ("+ ", theme::fg(theme::OK)),
        DetailMark::Removed => ("- ", theme::fg(theme::ERR)),
        DetailMark::Heading => ("", theme::bold(theme::FG)),
    };
    let room = width.saturating_sub(mark.len()).max(1);
    for (index, row) in broken(&visible(&detail.text), room).into_iter().enumerate() {
        let lead = match index {
            0 => Span::styled(mark, style),
            _ if mark.is_empty() => Span::raw(""),
            _ => Span::styled("↳ ", theme::dim()),
        };
        lines.push(Line::from(vec![lead, Span::styled(row, style)]));
    }
}

/// `text` in rows of at most `room` cells, broken after a space where one
/// fits. The rows joined are `text`.
fn broken(text: &str, room: usize) -> Vec<String> {
    let mut rows = vec![String::new()];
    let mut used = 0;
    for ch in text.chars() {
        let cells = ch.width().unwrap_or(0);
        let row = rows.last_mut().expect("one row");
        if used + cells > room {
            // Spaces that only indent the line are no place to break it.
            let next = match row.rfind(' ') {
                Some(at) if !row[..at].trim().is_empty() => row.split_off(at + 1),
                _ => String::new(),
            };
            used = next.width();
            rows.push(next);
        }
        rows.last_mut().expect("one row").push(ch);
        used += cells;
    }
    rows
}

/// `text` with tabs as spaces and every character a terminal would act on
/// or hide written as its code point.
fn visible(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for ch in text.chars() {
        match ch {
            '\t' => out.push_str("    "),
            ch if ch.is_control() || hidden(ch) => {
                out.push_str(&format!("<U+{:04X}>", ch as u32));
            }
            ch => out.push(ch),
        }
    }
    out
}

/// Characters that draw nothing or reorder what is around them: soft
/// hyphen, zero-width and direction marks, tags.
fn hidden(ch: char) -> bool {
    matches!(
        ch,
        '\u{AD}'
            | '\u{61C}'
            | '\u{180E}'
            | '\u{200B}'..='\u{200F}'
            | '\u{2028}'..='\u{202E}'
            | '\u{2060}'..='\u{206F}'
            | '\u{FEFF}'
            | '\u{E0000}'..='\u{E007F}'
    )
}

fn name(model: &Model, place: &Place) -> String {
    match place {
        Place::Row(key) => model
            .board
            .rows
            .iter()
            .find(|row| row.key == *key)
            .map_or_else(|| "worktree".into(), |row| row.name().to_string()),
        Place::Slot(SessionTarget::Manager) => "manager".into(),
        Place::Slot(SessionTarget::WtSource) => "wt source session".into(),
        Place::Slot(_) => "dotfiles session".into(),
    }
}

/// The overlay: the same decision with the room of the whole screen.
pub(super) fn modal(frame: &mut Frame<'_>, model: &mut Model, area: Rect) {
    let crate::Interaction::Decision(DecisionPrompt { place, scroll, .. }) = &model.interaction
    else {
        return;
    };
    let (place, scroll) = (place.clone(), *scroll);
    let mut modal = Modal::new(
        name(model, &place),
        vec![hint("space", "next"), hint("esc", "close")],
    );
    modal.border = COLOR;
    let decision = model.decision_of(&place);
    let width = usize::from(modal.place(area, MODAL_WIDTH, 1, false).width).saturating_sub(4);
    let Some(decision) = decision else {
        let outer = modal.place(area, MODAL_WIDTH, 1, false);
        let inner = modal.draw(frame, area, outer);
        frame.render_widget(
            Paragraph::new("Nothing is asked here any more.").style(theme::dim()),
            inner,
        );
        return;
    };
    let body = body(model, &decision, width);
    let choices = choices(model, &decision, width);
    let outer = modal.place(area, MODAL_WIDTH, body.len() + 1 + choices.len(), false);
    let inner = modal.draw(frame, area, outer);
    let room = usize::from(inner.height);
    let no_room = body.len().min(BODY_MIN) + 1 + choices.len() > room;
    let question = model.decisions.draft(&decision.id).done.len();
    let shows = Some((decision.id.clone(), question));
    let mut scroll = scroll;
    if let crate::Interaction::Decision(open) = &mut model.interaction {
        open.no_room = no_room;
        if open.scrolled != shows {
            open.scrolled = shows;
            scroll = 0;
        }
    }
    if no_room {
        frame.render_widget(
            Paragraph::new(
                wrap("Too much for this screen: enter opens the session.", width).join("\n"),
            )
            .style(theme::fg(theme::WARN)),
            inner,
        );
        return;
    }
    let shown = room - 1 - choices.len();
    let max_scroll = body.len().saturating_sub(shown);
    let scroll = scroll.min(max_scroll);
    let total = body.len();
    frame.render_widget(
        Paragraph::new(
            body.into_iter()
                .skip(scroll)
                .take(shown)
                .collect::<Vec<_>>(),
        ),
        Rect {
            height: shown as u16,
            ..inner
        },
    );
    pinned(
        frame,
        rule(max_scroll - scroll, true, width),
        choices,
        Rect {
            y: inner.y + shown as u16,
            height: inner.height - shown as u16,
            ..inner
        },
    );
    scrollbar(frame, outer, COLOR, total, scroll, shown);
    drew(model, decision.id);
    if let crate::Interaction::Decision(open) = &mut model.interaction {
        open.scroll = scroll;
        open.max_scroll = max_scroll;
    }
}

pub(super) fn pinned(
    frame: &mut Frame<'_>,
    rule: Line<'static>,
    choices: Vec<Line<'static>>,
    area: Rect,
) {
    let mut lines = vec![rule];
    lines.extend(choices);
    frame.render_widget(Paragraph::new(lines), area);
}

/// The decision's choices are on this frame, whole.
pub(super) fn drew(model: &mut Model, id: DecisionId) {
    let question = model.decisions.draft(&id).done.len();
    model.decisions.drew(id, question);
}

/// The list's title: how many prompts are open, and the key that goes there.
pub(super) fn count(model: &Model) -> Option<Span<'static>> {
    let open = model.open_prompt_count();
    (open > 0).then(|| {
        let what = if open == 1 { "prompt" } else { "prompts" };
        Span::styled(format!("· {open} {what} (space) "), theme::fg(COLOR))
    })
}

/// The glyph of a session's own marker while it waits on an answer.
pub(crate) fn session_glyph(harness: &str, state: &wt_core::SessionState) -> &'static str {
    use wt_core::session_state::{Activity, AskKind};
    match &state.activity {
        Activity::AwaitingUser { ask } => match ask {
            AskKind::Question => glyphs::ASK_QUESTION,
            AskKind::Permission { .. } | AskKind::Plan => glyphs::ASK_APPROVAL,
            AskKind::Dialog => badges::harness_glyph(harness),
        },
        _ => badges::harness_glyph(harness),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_long_line_breaks_between_words_and_loses_nothing() {
        let command = "    printf '%s\\n' one  two && rm -rf ./build/averyveryverylongname";
        for room in 1..70 {
            let rows = broken(command, room);
            assert_eq!(rows.concat(), command, "{room}");
            assert!(rows.iter().all(|row| row.width() <= room), "{room}");
        }
        assert_eq!(broken("rm -rf ./build", 10), ["rm -rf ", "./build"]);
        assert_eq!(broken("日本日本", 5), ["日本", "日本"]);
    }
}
