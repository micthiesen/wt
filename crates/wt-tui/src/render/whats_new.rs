//! "What's new" (`U`): the release notes this build carries, newest first.
//! The newest release is drawn in full, the four before it a step quieter
//! and the rest one line each, so the overlay reads as a changelog rather
//! than a wall of text. A bar in the left gutter marks the releases the last
//! update brought; it only informs, and there is nothing to clear.

use ratatui::{
    Frame,
    layout::Rect,
    style::Style,
    text::{Line, Span},
    widgets::Paragraph,
};
use wt_core::releases::{Release, Version};

use super::{
    overlays::{Modal, fit_spans, hint, scrollbar},
    text::{truncate_end, wrap},
};
use crate::{model::WhatsNewView, theme};

/// Widest the notes are laid out; longer lines wrap.
const CONTENT_MAX: usize = 76;
/// Releases drawn with their highlights; older ones get one line.
const DETAILED: usize = 5;
const BAR: &str = "▎ ";
const NO_BAR: &str = "  ";
const BULLET: &str = "• ";
const EMPTY: &str = "No release notes in this build.";

/// The overlay's lines at `width` cells (at most [`CONTENT_MAX`]): only
/// releases up to the running one, and the bar on those after `previous`.
pub(crate) fn lines(
    releases: &[Release],
    release: &wt_board::ReleaseView,
    width: usize,
) -> Vec<Line<'static>> {
    let width = width.clamp(1, CONTENT_MAX);
    let running = Version::parse(&release.running);
    let previous = release.previous.as_deref().and_then(Version::parse);
    let shown: Vec<&Release> = releases
        .iter()
        .filter(|entry| running.is_none_or(|running| entry.version <= running))
        .collect();
    if shown.is_empty() {
        return vec![Line::styled(EMPTY, theme::dim())];
    }
    let is_new = |entry: &Release| previous.is_some_and(|previous| previous < entry.version);
    let bar = |entry: &Release| {
        Span::styled(
            if is_new(entry) { BAR } else { NO_BAR },
            theme::fg(theme::OK),
        )
    };
    let mut lines = Vec::new();
    if let Some(previous) = previous
        && shown.iter().any(|entry| is_new(entry))
    {
        lines.push(Line::from(vec![
            Span::styled(BAR, theme::fg(theme::OK)),
            Span::styled(format!("new since v{previous}"), theme::dim()),
        ]));
        lines.push(Line::default());
    }
    let text_width = width.saturating_sub(NO_BAR.len()).max(1);
    for (index, entry) in shown.iter().take(DETAILED).enumerate() {
        if index > 0 {
            lines.push(Line::default());
        }
        let (version, title, bullet, body) = if index == 0 {
            (
                theme::bold(theme::ACCENT),
                theme::bold(theme::FG_BRIGHT),
                theme::fg(theme::ACCENT),
                theme::fg(theme::FG),
            )
        } else {
            (
                theme::fg(theme::ACCENT_ALT),
                theme::bold(theme::FG),
                theme::dim(),
                theme::fg(theme::FG_MID),
            )
        };
        lines.push(Line::from(vec![
            bar(entry),
            Span::styled(format!("v{}", entry.version), version),
            Span::raw("  "),
            Span::styled(entry.date.clone(), theme::dim()),
        ]));
        for part in wrap(&entry.title, text_width) {
            lines.push(Line::from(vec![bar(entry), Span::styled(part, title)]));
        }
        let bullet_width = text_width.saturating_sub(BULLET.chars().count()).max(1);
        for highlight in &entry.highlights {
            for (row, part) in wrap(highlight, bullet_width).into_iter().enumerate() {
                lines.push(Line::from(vec![
                    bar(entry),
                    Span::styled(if row == 0 { BULLET } else { "  " }, bullet),
                    Span::styled(part, body),
                ]));
            }
        }
    }
    let earlier = shown.get(DETAILED..).unwrap_or_default();
    if !earlier.is_empty() {
        lines.push(Line::default());
        lines.push(Line::from(vec![
            Span::raw(NO_BAR),
            Span::styled("Earlier", theme::bold(theme::FG_MID)),
        ]));
        let version_width = earlier
            .iter()
            .map(|entry| entry.version.to_string().len() + 1)
            .max()
            .unwrap_or(0);
        for entry in earlier {
            let version = format!("{:<version_width$}", format!("v{}", entry.version));
            let used = NO_BAR.len() + version_width + 2 + entry.date.len() + 2;
            lines.push(Line::from(vec![
                bar(entry),
                Span::styled(version, theme::fg(theme::FG_MID)),
                Span::raw("  "),
                Span::styled(entry.date.clone(), theme::dim()),
                Span::raw("  "),
                Span::styled(
                    truncate_end(&entry.title, width.saturating_sub(used)),
                    theme::dim(),
                ),
            ]));
        }
    }
    lines
}

pub(super) fn modal(
    frame: &mut Frame<'_>,
    area: Rect,
    releases: &[Release],
    release: &wt_board::ReleaseView,
    view: &mut WhatsNewView,
) {
    let title = if release.running.is_empty() {
        "What's new".to_owned()
    } else {
        format!("What's new · wt v{}", release.running)
    };
    let modal = Modal::new(
        title,
        vec![
            hint("j/k", "scroll"),
            hint("g/G", "top / bottom"),
            hint("esc / q / U", "close"),
        ],
    );
    // Sized by the widest layout, then laid out in the width it got.
    let place = |rows: usize| modal.place(area, CONTENT_MAX, rows, false);
    let width = place(lines(releases, release, CONTENT_MAX).len())
        .width
        .saturating_sub(4) as usize;
    let lines = lines(releases, release, width);
    let outer = place(lines.len());
    let body = modal.draw(frame, area, outer);
    let (width, visible) = (body.width as usize, body.height as usize);
    if width == 0 || visible == 0 {
        return;
    }
    view.max_scroll = lines.len().saturating_sub(visible);
    view.scroll = view.scroll.min(view.max_scroll);
    let total = lines.len();
    let rendered: Vec<Line<'static>> = lines
        .into_iter()
        .skip(view.scroll)
        .take(visible)
        .map(|line| Line::from(fit_spans(line.spans, width, Style::default())))
        .collect();
    frame.render_widget(Paragraph::new(rendered), body);
    scrollbar(frame, outer, modal.border, total, view.scroll, visible);
}

#[cfg(test)]
mod tests {
    use ratatui::{Terminal, backend::TestBackend, buffer::Buffer};
    use unicode_width::UnicodeWidthStr;

    use super::*;

    fn release(version: &str, title: &str, highlights: &[&str]) -> Release {
        Release {
            version: Version::parse(version).unwrap(),
            date: "2026-12-12".into(),
            title: title.into(),
            highlights: highlights.iter().map(|text| (*text).to_owned()).collect(),
        }
    }

    fn notes() -> Vec<Release> {
        let mut notes = vec![
            release(
                "0.2.39",
                "A release newer than the running build",
                &["Not shown"],
            ),
            release(
                "0.2.38",
                "Pause automations until a time; wt is macOS only",
                &[
                    "wt automations pause --until <time> ends the pause by itself",
                    "--except keeps chosen worktrees running while the rest pause",
                ],
            ),
            release(
                "0.2.37",
                "Remote hosts are gone",
                &["Every worktree is a linked Git worktree; the Rift backend is gone"],
            ),
            release("0.2.36", "wt done --again moves a waiting wake", &["One"]),
            release("0.2.35", "Before the update", &["Two"]),
            release("0.2.34", "Older still", &["Three"]),
        ];
        notes.extend((0..12).map(|patch| release(&format!("0.1.{patch}"), "An old one", &[])));
        notes.sort_by_key(|release| std::cmp::Reverse(release.version));
        notes
    }

    fn view(previous: Option<&str>) -> wt_board::ReleaseView {
        wt_board::ReleaseView {
            running: "0.2.38".into(),
            previous: previous.map(str::to_owned),
        }
    }

    fn text(lines: &[Line<'_>]) -> Vec<String> {
        lines.iter().map(ToString::to_string).collect()
    }

    #[test]
    fn the_newest_is_in_full_and_the_old_are_one_line_each() {
        let lines = lines(&notes(), &view(None), CONTENT_MAX);
        let text = text(&lines);
        assert_eq!(text[0], "  v0.2.38  2026-12-12");
        assert_eq!(
            text[1],
            "  Pause automations until a time; wt is macOS only"
        );
        assert_eq!(
            text[2],
            "  • wt automations pause --until <time> ends the pause by itself"
        );
        assert!(
            !text.iter().any(|line| line.contains("0.2.39")),
            "{text:#?}"
        );
        assert!(!text.iter().any(|line| line.contains("new since")));
        assert!(!text.iter().any(|line| line.contains(BAR.trim())));
        let earlier = text.iter().position(|line| line == "  Earlier").unwrap();
        assert_eq!(text[earlier + 1], "  v0.1.11  2026-12-12  An old one");
        assert_eq!(text.len(), earlier + 1 + 12);
        // Five releases are drawn in full, each one blank line apart.
        assert_eq!(
            text[..earlier]
                .iter()
                .filter(|line| line.is_empty())
                .count(),
            5
        );
        assert_eq!(lines[0].spans[1].style, theme::bold(theme::ACCENT));
        assert_eq!(lines[1].spans[1].style, theme::bold(theme::FG_BRIGHT));
    }

    #[test]
    fn releases_after_the_previous_version_carry_the_bar() {
        let lines = lines(&notes(), &view(Some("0.2.36")), CONTENT_MAX);
        let text = text(&lines);
        assert_eq!(text[0], "▎ new since v0.2.36");
        let barred: Vec<&String> = text[1..]
            .iter()
            .filter(|line| line.starts_with('▎'))
            .collect();
        assert!(barred.iter().any(|line| line.contains("v0.2.38")));
        assert!(barred.iter().any(|line| line.contains("v0.2.37")));
        assert!(!barred.iter().any(|line| line.contains("v0.2.36")));
        assert_eq!(lines[0].spans[0].style, theme::fg(theme::OK));
    }

    #[test]
    fn bullets_wrap_under_their_text_at_a_narrow_width() {
        let lines = lines(&notes(), &view(None), 30);
        let text = text(&lines);
        for line in &text {
            assert!(line.width() <= 30, "{line:?}");
        }
        let first = text
            .iter()
            .position(|line| line.starts_with("  • wt"))
            .unwrap();
        assert!(
            text[first + 1].starts_with("    "),
            "{:?}",
            &text[first..first + 2]
        );
        assert!(text.iter().any(|line| line.ends_with('…')));
    }

    #[test]
    fn a_build_without_notes_says_so() {
        assert_eq!(text(&lines(&[], &view(None), CONTENT_MAX)), [EMPTY]);
    }

    fn draw(width: u16, height: u16, previous: Option<&str>) -> (Buffer, WhatsNewView) {
        let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
        let mut state = WhatsNewView::default();
        terminal
            .draw(|frame| modal(frame, frame.area(), &notes(), &view(previous), &mut state))
            .unwrap();
        (terminal.backend().buffer().clone(), state)
    }

    fn rows(buffer: &Buffer) -> Vec<String> {
        (0..buffer.area.height)
            .map(|y| {
                (0..buffer.area.width)
                    .map(|x| buffer[(x, y)].symbol())
                    .collect()
            })
            .collect()
    }

    #[test]
    fn the_overlay_draws_at_the_usual_size_and_narrow() {
        let (buffer, state) = draw(150, 45, Some("0.2.36"));
        let screen = rows(&buffer).join("\n");
        assert!(screen.contains("What's new · wt v0.2.38"), "{screen}");
        assert!(screen.contains("new since v0.2.36"), "{screen}");
        assert!(screen.contains("esc / q / U close"), "{screen}");
        let frame_width = rows(&buffer)
            .iter()
            .find(|row| row.contains("What's new"))
            .map(|row| row.trim().width())
            .unwrap();
        assert!(frame_width <= CONTENT_MAX + 4, "{frame_width}");
        assert!(screen.contains("Earlier"), "{screen}");
        assert!(state.max_scroll < 12, "{}", state.max_scroll);

        let (buffer, state) = draw(60, 20, None);
        let screen = rows(&buffer).join("\n");
        assert!(screen.contains("v0.2.38"), "{screen}");
        assert!(state.max_scroll > 0, "the rest scrolls");
    }
}
