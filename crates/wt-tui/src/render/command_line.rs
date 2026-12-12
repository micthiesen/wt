//! The command line (`:`) in the footer, and the panel that takes the
//! footer's place to show a command's output: the board stays in view above
//! it, as it does above a textarea.

use ratatui::{
    Frame,
    layout::Rect,
    style::{Modifier, Style},
    text::{Line, Span},
    widgets::{Block, BorderType, Borders, Padding, Paragraph},
};
use unicode_width::UnicodeWidthStr;

use super::text::{self, truncate_end};
use crate::{
    Interaction, Model,
    model::{CommandLine, runs_command},
    theme,
};

const LABEL: &str = ":";
/// The border and the hint row.
const CHROME: u16 = 3;

pub(super) fn footer(frame: &mut Frame<'_>, area: Rect, open: &CommandLine, base: Style) {
    let key = |text: &'static str| {
        Span::styled(text, base.fg(theme::ACCENT).add_modifier(Modifier::BOLD))
    };
    let words = |text: &'static str| Span::styled(text, base.fg(theme::FG_DIM));
    let mut trailing: Vec<Span<'static>> = Vec::new();
    if let Some(error) = open.error {
        trailing.push(Span::styled(format!("{error} "), base.fg(theme::WARN)));
    }
    if area.width >= 80 {
        trailing.extend([
            key("↑↓"),
            words(" history · "),
            key("enter"),
            words(" run · "),
            key("esc"),
            words(" cancel "),
        ]);
    }
    let trailing_width: usize = trailing.iter().map(|span| span.content.width()).sum();
    let label_width = (LABEL.width() + 2) as u16;
    let room = area
        .width
        .saturating_sub(label_width + trailing_width as u16 + 1) as usize;
    let (typed, cursor) = open.editor.viewport(room);
    let mut spans = vec![
        Span::raw(" "),
        Span::styled(LABEL, base.fg(theme::ACCENT).add_modifier(Modifier::BOLD)),
        Span::raw(" "),
        Span::styled(text::fit(&typed, room), base.fg(theme::FG_BRIGHT)),
    ];
    spans.extend(trailing);
    frame.render_widget(Paragraph::new(Line::from(spans)).style(base), area);
    if room > 0 {
        frame.set_cursor_position((area.x + label_width + cursor, area.y));
    }
}

/// Rows the panel takes on a screen this size, when a command is running or
/// has output on show: its output, up to half the screen.
pub(super) fn panel_height(model: &Model, area: Rect) -> Option<u16> {
    let body = match &model.interaction {
        Interaction::Output(panel) => panel.lines.len().max(1),
        Interaction::Loading(loading) if runs_command(&loading.action) => 1,
        _ => return None,
    };
    let most = (area.height / 2).saturating_sub(CHROME).max(1) as usize;
    Some(body.min(most) as u16 + CHROME)
}

pub(super) fn panel(frame: &mut Frame<'_>, model: &mut Model, area: Rect) {
    let surface = Style::new().bg(theme::BG_ALT).fg(theme::FG);
    let title = match &model.interaction {
        Interaction::Output(panel) => panel.title.as_str(),
        Interaction::Loading(loading) => loading.title.as_str(),
        _ => return,
    };
    let title = truncate_end(
        &wt_core::sanitize_terminal_text(title),
        area.width.saturating_sub(6) as usize,
    );
    let block = Block::new()
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(surface.fg(theme::ACCENT))
        .style(surface)
        .padding(Padding::horizontal(1))
        .title(Line::from(vec![
            Span::styled(" ", surface),
            Span::styled(
                title,
                surface.fg(theme::FG_BRIGHT).add_modifier(Modifier::BOLD),
            ),
            Span::styled(" ", surface),
        ]));
    let inner = block.inner(area);
    frame.render_widget(block, area);
    if inner.height < 2 || inner.width == 0 {
        return;
    }
    let body = Rect {
        height: inner.height - 1,
        ..inner
    };
    let hint_area = Rect {
        y: inner.y + inner.height - 1,
        height: 1,
        ..inner
    };
    let key = |text: &'static str| {
        Span::styled(text, surface.fg(theme::ACCENT).add_modifier(Modifier::BOLD))
    };
    let words = |text: &'static str| Span::styled(text, surface.fg(theme::FG_DIM));
    // The footer that shows a key's feedback is under the panel.
    let toast = model
        .toast
        .clone()
        .filter(|(message, _)| !message.trim().is_empty());
    let mut hints = match &mut model.interaction {
        Interaction::Loading(loading) => {
            frame.render_widget(
                Paragraph::new(Line::styled(
                    super::overlays::loading_text(loading.started.elapsed()),
                    surface.fg(theme::FG_DIM),
                )),
                body,
            );
            vec![key("esc"), words(" cancel")]
        }
        Interaction::Output(panel) => {
            let rows = body.height as usize;
            panel.rows = rows;
            panel.max_scroll = panel.lines.len().saturating_sub(rows);
            panel.scroll = panel.scroll.min(panel.max_scroll);
            let width = body.width as usize;
            let lines: Vec<Line<'static>> = if panel.lines.is_empty() {
                vec![Line::styled("(no output)", surface.fg(theme::FG_DIM))]
            } else {
                panel
                    .lines
                    .iter()
                    .skip(panel.scroll)
                    .take(rows)
                    .map(|line| {
                        Line::from(truncate_end(&wt_core::sanitize_terminal_line(line), width))
                    })
                    .collect()
            };
            frame.render_widget(Paragraph::new(lines).style(surface), body);
            let mut hints = Vec::new();
            if panel.max_scroll > 0 {
                hints.extend([key("j/k"), words(" scroll · ")]);
            }
            if !panel.lines.is_empty() {
                hints.extend([key("y"), words(" copy · ")]);
            }
            hints.extend([
                key(":"),
                words(" new command · "),
                key("esc"),
                words(" close"),
            ]);
            if panel.max_scroll > 0 {
                let shown = (panel.scroll + rows).min(panel.lines.len());
                hints.push(Span::styled(
                    format!(" · {shown}/{}", panel.lines.len()),
                    surface.fg(theme::FG_DIM),
                ));
            }
            hints
        }
        _ => return,
    };
    if let Some((message, tone)) = toast {
        let color = match tone {
            crate::model::ToastTone::Failed => theme::ERR,
            crate::model::ToastTone::Notice => theme::WARN,
            _ => theme::FG,
        };
        hints.push(Span::styled(format!("   {message}"), surface.fg(color)));
    }
    frame.render_widget(Paragraph::new(Line::from(hints)), hint_area);
}
