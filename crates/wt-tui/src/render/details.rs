//! The details pane for the selected row, review request, or folded section.
//!
//! Layout follows a churn-rate order: stable identity at the top (title,
//! work status), then one definition row per configured `[ui].rows` group
//! with right-aligned dim labels, then the dynamic blocks (rebase and
//! conflicts, paused automations, session summary, prose details, PR
//! comments). Every line is pre-wrapped to the pane width here so the
//! paragraph never re-wraps, which keeps cell accounting and scroll exact.
//!
//! Glyphs and colors come from `badges` so the same fact wears the same
//! icon here and in the list.

use ratatui::{
    Frame,
    layout::{Margin, Rect},
    style::{Modifier, Style},
    text::{Line, Span},
    widgets::{Paragraph, Scrollbar, ScrollbarOrientation, ScrollbarState},
};
use unicode_width::UnicodeWidthStr;
use wt_core::WorkState;

use super::text::{age, now_ms, truncate_end, truncate_start, wrap};
use crate::{
    BoardRow, BoardSection, CheckState, DisplayPolicy, GuideView, LocalStamp, Model, OwedView,
    PrPresentation, PreparedDetailGroup, ReviewRequestRow, ReviewState, SessionView,
    WatchActionKind, WatchConditionView, WatchTruth, WatchView, badges, glyphs, theme,
};

/// Conflicting files listed before collapsing into a `+N more` tail.
const MAX_CONFLICT_FILES: usize = 8;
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

/// Most cells of a step's prompt, a check's first line or a notification
/// text shown on its line.
const OWED_HEADLINE_CELLS: usize = 80;
/// Fewest worth showing on the item's own line; with less left the line
/// wraps and the text takes the most.
const OWED_HEADLINE_MIN_CELLS: usize = 16;
/// Cells before an owed item's "when": its mark and the gap. Everything an
/// item says starts in this column.
const OWED_LEAD_CELLS: usize = 2;
/// Fewest cells an item's "when" keeps beside a right-aligned detail; with
/// less, the detail follows the "when" instead.
const OWED_WHEN_MIN_CELLS: usize = 14;
/// Notifications the pane lists for one row; `wt watch` lists the rest.
const WATCH_LINES_MAX: usize = 6;

type Spans = Vec<Span<'static>>;
/// The controller's local labels for instants (`Board::history_times`).
type Times = std::collections::BTreeMap<u64, LocalStamp>;

pub(crate) fn render(frame: &mut Frame<'_>, model: &mut Model, area: Rect) {
    let title = pane_title(model);
    let pending = model
        .selected_row()
        .map(|row| super::status::row_pending(model, &row.key))
        .unwrap_or_default();
    let pending = super::status::pending_chip(&pending, ratatui::style::Style::new());
    let pending_width: usize = pending
        .iter()
        .map(|span| unicode_width::UnicodeWidthStr::width(span.content.as_ref()) + 1)
        .sum();
    // A row's border names it as the list does: its prefix, then its slug.
    let lead = model
        .selected_row()
        .filter(|row| !row.slug.is_empty())
        .map(|row| {
            let marker = badges::marker(row, &model.board.display);
            badges::prefix(
                marker.glyph,
                theme::fg(marker.color),
                row.number,
                row.number.is_some(),
                theme::fg(theme::FG_DIM),
            )
            .to_vec()
        })
        .unwrap_or_default();
    let lead_width: usize = lead
        .iter()
        .map(|span| unicode_width::UnicodeWidthStr::width(span.content.as_ref()))
        .sum();
    let title = truncate_end(
        &title,
        usize::from(area.width).saturating_sub(6 + pending_width + lead_width),
    );
    // A row's details reflect only its own host's sources.
    let block = match model.selected_row() {
        Some(row) => super::status::row_pane(
            lead,
            title,
            pending,
            row.host.as_deref(),
            super::status::DETAILS,
            model,
        ),
        None => super::status::pane_with(title, pending, super::status::DETAILS, model),
    };
    let inner = block.inner(area);
    frame.render_widget(block, area);
    if inner.width < 3 || inner.height == 0 {
        return;
    }
    // One cell of padding each side; the right one doubles as the
    // scrollbar's gutter so a thumb never sits on text. A blank first line
    // keeps the title off the border however long the content is; it
    // scrolls away with the content, and a pane of three rows or fewer
    // spends them all on content.
    let mut content = inner.inner(Margin {
        vertical: 0,
        horizontal: 1,
    });
    let width = usize::from(content.width).max(1);
    let mut lines = build(model, width, usize::from(content.height));
    model.details_more = expandable(model, width);
    if content.height > 3 {
        lines.insert(0, Line::default());
    }
    // A section's key hint is its last line, pinned to the pane's bottom
    // row: it never scrolls out of sight and does not float mid-pane under
    // a short list.
    let section_view = model.selected_row().is_none()
        && model.selected_review().is_none()
        && model.selected_section().is_some();
    if section_view && content.height > 2 {
        let overflows = lines.len() > usize::from(content.height);
        let hint = lines.pop().unwrap_or_default();
        if overflows && lines.last().is_some_and(|line| line.width() == 0) {
            lines.pop();
        }
        content.height -= 1;
        frame.render_widget(
            Paragraph::new(hint),
            Rect {
                y: content.y + content.height,
                height: 1,
                ..content
            },
        );
    }
    let height = usize::from(content.height);
    let max_scroll = lines.len().saturating_sub(height);
    let scroll = usize::from(model.details_scroll).min(max_scroll);
    model.details_scroll = u16::try_from(scroll).unwrap_or(u16::MAX);
    let total = lines.len();
    let mut urls: Vec<String> = lines
        .iter()
        .flat_map(|line| &line.spans)
        .filter(|span| span.style == link_style() && span.content.contains("://"))
        .map(|span| span.content.to_string())
        .collect();
    urls.dedup();
    frame.render_widget(
        Paragraph::new(lines).scroll((model.details_scroll, 0)),
        content,
    );
    // A web address cut across lines stays underlined text, not a link.
    for url in urls {
        if let Some(area) = find_text(frame.buffer_mut(), content, &url) {
            model.hyperlinks.push(super::Hyperlink { area, url });
        }
    }
    if let Some(url) = model
        .selected_row()
        .filter(|_| model.board.display.guides)
        .and_then(|row| row.guide.as_ref())
        .map(|guide| guide.url.clone())
        && let Some(link) = guide_link(frame.buffer_mut(), content)
    {
        model.hyperlinks.push(super::Hyperlink { area: link, url });
    }
    if total > height {
        let mut state = ScrollbarState::new(max_scroll).position(scroll);
        frame.render_stateful_widget(
            Scrollbar::new(ScrollbarOrientation::VerticalRight)
                .begin_symbol(None)
                .end_symbol(None)
                .track_symbol(Some("│"))
                .track_style(theme::fg(theme::BORDER))
                .thumb_symbol("┃")
                .thumb_style(theme::fg(theme::FG_DIM)),
            area.inner(Margin {
                vertical: 1,
                horizontal: 0,
            }),
            &mut state,
        );
    }
}

fn pane_title(model: &Model) -> String {
    if let Some(row) = model.selected_row() {
        // The prefix before it carries the ID (`render`).
        return if row.slug.is_empty() {
            "details".into()
        } else {
            row.slug.clone()
        };
    }
    if let Some(review) = model.selected_review() {
        return format!("review #{}", review.number);
    }
    if let Some(section) = model.selected_section() {
        return format!("{} · {}", section.title, section.rows.len());
    }
    "details".into()
}

fn build(model: &Model, width: usize, height: usize) -> Vec<Line<'static>> {
    if let Some(row) = model.selected_row() {
        return row_lines(row, model, width);
    }
    if let Some(review) = model.selected_review() {
        return review_lines(review, width);
    }
    if let Some(section) = model.selected_section() {
        return section_lines(section, model, width, height);
    }
    vec![Line::styled(
        if model.board.review_requests.is_empty() {
            "No worktree selected."
        } else {
            "Review requests · Tab to fold or expand"
        },
        theme::dim(),
    )]
}

// ---------------------------------------------------------------------------
// Worktree rows

fn row_lines(row: &BoardRow, model: &Model, width: usize) -> Vec<Line<'static>> {
    let policy = &model.board.display;
    let now = now_ms();
    // Nearly every title is an agent's; only a person's is worth marking.
    let source = (row.title_source == crate::TitleSource::User).then_some("user");
    let mut lines = title_lines(&row.title, source, width);
    let times = &model.board.history_times;
    let work = work_status_block(row, width);
    // The facts follow the title directly, as in TS; a status block gets a
    // blank line after it.
    if !work.is_empty() {
        lines.extend(work);
        lines.push(Line::default());
    }

    // The path says nothing the slug in the border does not. A host on an
    // older build still sends the group.
    let groups: Vec<&PreparedDetailGroup> = row
        .detail_groups
        .iter()
        .filter(|group| group.id != "path")
        .collect();
    let label_width = label_column(&groups);
    let full_permissions = model.board.session_full_permissions.contains(&row.key);
    for group in groups {
        lines.extend(definition(
            row,
            group,
            policy,
            full_permissions,
            label_width,
            width,
            now,
        ));
    }

    // What the row owes follows its facts, in full: the pane scrolls.
    let owes = owes_block_with(row, times, width, model.details_expanded);
    if !owes.is_empty() {
        if lines.last().is_some_and(|line| line.width() > 0) {
            lines.push(Line::default());
        }
        lines.extend(owes);
    }

    let leftovers = row
        .details
        .iter()
        .filter(|line| !line.trim().is_empty())
        .collect::<Vec<_>>();
    if !leftovers.is_empty() {
        lines.push(Line::default());
        for detail in leftovers {
            lines.extend(
                wrap(detail, width)
                    .into_iter()
                    .map(|line| Line::styled(line, theme::fg(theme::FG_MID))),
            );
        }
    }

    let rebase = rebase_block(row, policy, width);
    if !rebase.is_empty() {
        lines.push(Line::default());
        lines.extend(rebase);
    }

    let others = other_prs_block(row, width);
    if !others.is_empty() {
        lines.push(Line::default());
        lines.extend(others);
    }

    if row.automations_paused && (policy.automations || !row.watches.is_empty()) {
        lines.push(Line::default());
        lines.push(fit_line(
            vec![
                Span::styled(format!("{} ", glyphs::PAUSE), theme::fg(theme::WARN)),
                Span::styled(
                    "automations paused for this worktree (ctrl+a resumes)",
                    theme::dim(),
                ),
            ],
            width,
        ));
    }

    if let Some(summary) = badges::active_session(row, policy)
        .or_else(|| row.sessions.first())
        .and_then(|session| session.summary.as_deref())
        .filter(|summary| !summary.trim().is_empty())
    {
        lines.push(Line::default());
        lines.extend(
            wrap(summary.trim(), width)
                .into_iter()
                .map(|line| Line::styled(line, theme::fg(theme::FG_MID))),
        );
    }

    if let Some(pr) = &row.pr {
        lines.extend(comment_lines(pr, width));
    }
    lines
}

/// The full title, wrapped to the pane, with a dim `(source)` tag on the
/// last line when it fits and on its own line when it does not.
fn title_lines(title: &str, source: Option<&str>, width: usize) -> Vec<Line<'static>> {
    let text = if title.trim().is_empty() {
        "(untitled)"
    } else {
        title
    };
    let mut wrapped = wrap(text, width);
    // Regular weight, like the TS pane: the border already names the slug,
    // and a bold title outshouts the status banner beneath it.
    let style = Style::new().fg(theme::FG_BRIGHT);
    let tag = source.map(|source| format!(" ({source})"));
    let last = wrapped.pop().unwrap_or_default();
    let mut lines = wrapped
        .into_iter()
        .map(|line| Line::styled(line, style))
        .collect::<Vec<_>>();
    match tag {
        Some(tag) if last.width() + tag.width() <= width => {
            lines.push(Line::from(vec![
                Span::styled(last, style),
                Span::styled(tag, theme::dim()),
            ]));
        }
        Some(tag) => {
            lines.push(Line::styled(last, style));
            lines.push(Line::styled(
                truncate_end(tag.trim_start(), width),
                theme::dim(),
            ));
        }
        None => lines.push(Line::styled(last, style)),
    }
    lines
}

fn group_label(group: &PreparedDetailGroup) -> String {
    match group.id.as_str() {
        "claude" => "ai".into(),
        "branch" | "issue" | "dev" | "pr" | "guide" | "git" => group.id.clone(),
        _ => group.label.to_lowercase(),
    }
}

/// Label column: the widest label present plus a one-cell gap.
fn label_column(groups: &[&PreparedDetailGroup]) -> usize {
    groups
        .iter()
        .map(|group| group_label(group).width())
        .max()
        .unwrap_or(0)
        .max(3)
        + 1
}

fn label_span(label: &str, label_width: usize) -> Span<'static> {
    let label = truncate_end(label, label_width.saturating_sub(1));
    let pad = label_width.saturating_sub(label.width() + 1);
    Span::styled(format!("{}{label} ", " ".repeat(pad)), theme::dim())
}

/// One labeled definition row, plus any continuation lines aligned to the
/// value column.
fn definition(
    row: &BoardRow,
    group: &PreparedDetailGroup,
    policy: &DisplayPolicy,
    full_permissions: bool,
    label_width: usize,
    width: usize,
    now: u64,
) -> Vec<Line<'static>> {
    let value_width = width.saturating_sub(label_width).max(1);
    let mut values: Vec<Spans> = match group.id.as_str() {
        "branch" => vec![branch_value(row, group, value_width)],
        "issue" => vec![issue_value(row)],
        "dev" => vec![dev_value(row)],
        "guide" => vec![guide_value(row)],
        "pr" => pr_value(row, policy, value_width),
        "claude" => session_values(row, policy, full_permissions),
        "git" => vec![git_value(row, value_width, now)],
        _ => group
            .lines
            .iter()
            .flat_map(|line| wrap(line, value_width))
            .map(|line| vec![Span::styled(line, theme::fg(theme::FG))])
            .collect(),
    };
    if let Some(error) = &group.error {
        values.extend(
            wrap(error, value_width)
                .into_iter()
                .map(|line| vec![Span::styled(line, theme::fg(theme::ERR))]),
        );
    }
    if values.is_empty() {
        values.push(vec![no_value()]);
    }
    let label = group_label(group);
    values
        .into_iter()
        .enumerate()
        .map(|(index, value)| {
            let mut spans = vec![if index == 0 {
                label_span(&label, label_width)
            } else {
                Span::raw(" ".repeat(label_width))
            }];
            spans.extend(value);
            fit_line(spans, width)
        })
        .collect()
}

/// `<branch> → <base>`. The branch gives up cells, never the base: a cut
/// branch is still recognizable (the slug is the pane title) while a cut
/// target says nothing about where the work lands.
fn branch_value(row: &BoardRow, group: &PreparedDetailGroup, width: usize) -> Spans {
    let branch = if row.branch.is_empty() {
        "(none)"
    } else {
        row.branch.as_str()
    };
    let base = group
        .lines
        .get(1)
        .map(String::as_str)
        .filter(|base| !base.is_empty())
        .or_else(|| row_base(row));
    // The glyph puts the branch in the column every other value starts in.
    let glyph = Span::styled(format!("{}  ", glyphs::BRANCH), theme::dim());
    let width = width.saturating_sub(glyph.content.width());
    let Some(base) = base else {
        return vec![
            glyph,
            Span::styled(truncate_end(branch, width), theme::fg(theme::FG)),
        ];
    };
    let forked = group.lines.get(2).is_some_and(|tag| tag == "forked");
    let tail = format!(" → {base}{}", if forked { " (forked)" } else { "" });
    let branch = truncate_end(branch, width.saturating_sub(tail.width()).max(8));
    let mut spans = vec![
        glyph,
        Span::styled(branch, theme::fg(theme::FG)),
        Span::styled(" → ", theme::dim()),
        Span::styled(base.to_owned(), theme::fg(theme::FG)),
    ];
    if forked {
        spans.push(Span::styled(" (forked)", theme::dim()));
    }
    spans
}

/// The base the row forks from and lands on: the branch group's prepared
/// base, else the row's recorded base. `None` when neither is known.
fn row_base(row: &BoardRow) -> Option<&str> {
    row.detail_groups
        .iter()
        .find(|group| group.id == "branch")
        .and_then(|group| group.lines.get(1))
        .map(String::as_str)
        .or(row.base_branch.as_deref())
        .filter(|base| !base.is_empty())
}

fn issue_value(row: &BoardRow) -> Spans {
    let github = row
        .github_issue_url
        .as_deref()
        .and_then(|url| url.rsplit('/').next())
        .filter(|number| !number.is_empty() && number.bytes().all(|b| b.is_ascii_digit()));
    let Some(id) = row.issue_id.as_deref().filter(|id| !id.is_empty()) else {
        return match github {
            Some(number) => vec![Span::styled(format!("#{number}"), theme::fg(theme::FG))],
            None => vec![no_value()],
        };
    };
    let badges::Badge { glyph, color } =
        badges::issue_status_badge(row.issue_status.as_deref().unwrap_or_default());
    let mut spans = vec![Span::styled(format!("{glyph}  #{id}"), theme::fg(color))];
    if let Some(number) = github {
        spans.push(Span::styled(" ← ", theme::dim()));
        spans.push(Span::styled(format!("#{number}"), theme::fg(theme::FG)));
    }
    if let Some(status) = row.issue_status.as_deref().filter(|s| !s.is_empty()) {
        spans.push(Span::styled(" · ", theme::dim()));
        spans.push(Span::styled(status.to_owned(), theme::fg(color)));
    }
    spans
}

/// Display text of the guide link in its own row; [`guide_link`] finds it
/// on screen.
const GUIDE_LINK: &str = "change guide";
/// The guide link's text at the end of the PR line.
const GUIDE_WORD: &str = "guide";

/// Where the guide link landed: its own row, else the PR line's book glyph
/// and word, else the bare glyph when the pane is narrow.
fn guide_link(buf: &ratatui::buffer::Buffer, area: Rect) -> Option<Rect> {
    find_text(buf, area, GUIDE_LINK)
        .or_else(|| find_text(buf, area, &format!("{}  {GUIDE_WORD}", glyphs::BOOK)))
        .or_else(|| find_text(buf, area, glyphs::BOOK))
}

/// The recorded guide and whether it still describes this HEAD.
fn guide_value(row: &BoardRow) -> Spans {
    let Some(guide) = &row.guide else {
        return vec![Span::styled("none recorded", theme::dim())];
    };
    let (freshness, color) = match guide.current {
        Some(true) => ("current", theme::OK),
        Some(false) => ("outdated: commits since", theme::WARN),
        None => ("freshness unknown", theme::FG_DIM),
    };
    vec![
        Span::styled(
            GUIDE_LINK,
            theme::fg(theme::INFO).add_modifier(ratatui::style::Modifier::UNDERLINED),
        ),
        Span::styled(format!(" · {freshness}"), theme::fg(color)),
    ]
}

/// Where `text` first appears inside `area`, as a one-row rectangle.
fn find_text(buf: &ratatui::buffer::Buffer, area: Rect, text: &str) -> Option<Rect> {
    let chars = text.chars().collect::<Vec<_>>();
    let width = u16::try_from(chars.len()).ok()?;
    for y in area.top()..area.bottom() {
        for x in area.left()..area.right().saturating_sub(width.saturating_sub(1)) {
            if chars.iter().enumerate().all(|(i, ch)| {
                buf[(x + i as u16, y)]
                    .symbol()
                    .chars()
                    .eq(std::iter::once(*ch))
            }) {
                return Some(Rect::new(x, y, width, 1));
            }
        }
    }
    None
}

/// Dev server: the prepared summary when the host provides one, else the
/// URL of a live server, else quiet.
fn dev_value(row: &BoardRow) -> Spans {
    let live = row.environment_live || row.dev_url.is_some();
    let Some(text) = row.dev_status.clone().or_else(|| row.dev_url.clone()) else {
        // Without a typed fact the state is unknown, not stopped; the
        // host's prose line (below the rows) carries what it knows.
        return vec![no_value()];
    };
    if live {
        glyph_text(glyphs::BOLT, &text, theme::WARN)
    } else {
        glyph_text(glyphs::BAN, &text, theme::FG_DIM)
    }
}

/// The PR line, ending with the change guide when one is recorded and no
/// `guide` row of its own shows it. The guide drops first on a narrow pane.
fn pr_value(row: &BoardRow, policy: &DisplayPolicy, width: usize) -> Vec<Spans> {
    let mut segments = pr_segments(row.pr.as_ref(), policy);
    let standalone = row.detail_groups.iter().any(|group| group.id == "guide");
    if policy.guides
        && !standalone
        && let Some(guide) = &row.guide
    {
        let segments =
            segments.get_or_insert_with(|| vec![Segment::new(1, vec![vec![no_value()]])]);
        segments.push(guide_segment(guide));
    }
    // Only an error is known; the caller renders it from the group.
    segments.map_or_else(Vec::new, |segments| vec![fit_segments(segments, width)])
}

/// Linked `guide`, colored by whether it still describes this HEAD.
fn guide_segment(guide: &GuideView) -> Segment {
    let color = match guide.current {
        Some(true) => theme::OK,
        Some(false) => theme::WARN,
        None => theme::FG_DIM,
    };
    let glyph = Span::styled(format!("{}  ", glyphs::BOOK), theme::fg(color));
    Segment::new(
        7,
        vec![
            vec![
                glyph.clone(),
                Span::styled(
                    GUIDE_WORD,
                    theme::fg(color).add_modifier(ratatui::style::Modifier::UNDERLINED),
                ),
            ],
            vec![glyph],
        ],
    )
}

/// `None` only when an error is all that is known about the PR.
fn pr_segments(pr: Option<&PrPresentation>, policy: &DisplayPolicy) -> Option<Vec<Segment>> {
    let dash = || Some(vec![Segment::new(1, vec![vec![no_value()]])]);
    let Some(pr) = pr else {
        return dash();
    };
    let Some(number) = pr.number else {
        return if pr.error.is_some() { None } else { dash() };
    };
    let state = badges::pr_state_badge(pr);
    let id = format!("#{number}");
    let mut segments = vec![Segment::new(
        1,
        vec![
            glyph_text(state.glyph, &id, state.color),
            vec![Span::styled(id.clone(), theme::fg(state.color))],
        ],
    )];
    if let Some(queue) = &pr.merge_queue {
        let (label, color) = badges::merge_queue_state(&queue.state);
        segments.push(Segment::new(
            2,
            vec![
                glyph_text(
                    glyphs::MERGE_QUEUE,
                    &format!("#{} {label}", queue.position),
                    color,
                ),
                glyph_text(glyphs::MERGE_QUEUE, &format!("#{}", queue.position), color),
            ],
        ));
    } else if pr.auto_merge_armed && pr.is_open() {
        segments.push(Segment::new(
            6,
            vec![
                glyph_text(glyphs::MERGE_QUEUE, "auto-merge", theme::INFO),
                glyph_text(glyphs::MERGE_QUEUE, "auto", theme::INFO),
            ],
        ));
    }
    // GitHub dropped the merge wt armed and nothing holds it now. The same
    // words `wt wait` and `wt fleet` give, from the same rule.
    if let Some(why) = &pr.queue_removal {
        segments.push(Segment::new(
            2,
            vec![
                glyph_text(glyphs::MERGE_QUEUE, why, theme::WARN),
                glyph_text(glyphs::MERGE_QUEUE, "removed", theme::WARN),
            ],
        ));
    }
    if pr.is_open() {
        if let Some(checks) = badges::check_badge(pr.checks) {
            let text = if pr.checks == CheckState::Pending {
                "checks pending"
            } else {
                "checks"
            };
            let mut modes = Vec::new();
            if pr.checks == CheckState::Fail && !pr.failed_checks.is_empty() {
                modes.push(glyph_text(
                    checks.glyph,
                    &format!("checks: {}", pr.failed_checks.join(", ")),
                    checks.color,
                ));
            }
            modes.push(glyph_text(checks.glyph, text, checks.color));
            segments.push(Segment::new(3, modes));
        }
        if !pr.draft
            && let Some(review) = badges::review_badge(pr.review, policy)
        {
            let text = match pr.review {
                ReviewState::Approved => "approved",
                ReviewState::ChangesRequested => "changes requested",
                ReviewState::Pending => "review pending",
                _ => "no reviewers",
            };
            segments.push(Segment::new(
                4,
                vec![glyph_text(review.glyph, text, review.color)],
            ));
        }
        if let Some(bot) = badges::review_bot_badge(pr, policy)
            && let Some(view) = &pr.review_bot
        {
            let whimsy = policy.review_bot_carrot;
            let stale = if view.stale { " (old head)" } else { "" };
            let modes = match view.state.as_str() {
                "unresolved" => {
                    let noun = if whimsy { "carrot" } else { "issue" };
                    let plural = if view.unresolved == 1 { "" } else { "s" };
                    vec![
                        glyph_text(
                            bot.glyph,
                            &format!("{} {noun}{plural}{stale}", view.unresolved),
                            bot.color,
                        ),
                        glyph_text(bot.glyph, &view.unresolved.to_string(), bot.color),
                    ]
                }
                "pending" => vec![glyph_text(
                    bot.glyph,
                    if whimsy { "grazing" } else { "reviewing" },
                    bot.color,
                )],
                _ => vec![glyph_text(
                    bot.glyph,
                    &format!("{}{stale}", if whimsy { "resting" } else { "reviewed" }),
                    bot.color,
                )],
            };
            segments.push(Segment::new(5, modes));
        }
    }
    Some(segments)
}

/// The row's sessions, the one F12 attaches to first. With none, the
/// primary harness and how to start one. `full_permissions`: the row's
/// Claude Code and Codex sessions start without permission prompts, which
/// their lines (or the line saying how to start one) say.
fn session_values(row: &BoardRow, policy: &DisplayPolicy, full_permissions: bool) -> Vec<Spans> {
    let full = |harness: &str, mut spans: Spans| {
        if full_permissions && matches!(harness.to_ascii_lowercase().as_str(), "claude" | "codex") {
            spans.push(Span::styled(" · full permissions", theme::fg(theme::WARN)));
        }
        spans
    };
    if row.sessions.is_empty() {
        let harness = if policy.primary_harness.is_empty() {
            "Claude"
        } else {
            policy.primary_harness.as_str()
        };
        return vec![full(
            harness,
            vec![
                Span::styled(
                    format!("{}  ", badges::harness_glyph(harness)),
                    theme::fg(badges::harness_color(harness)),
                ),
                Span::styled(format!("primary: {harness} · F12 to start"), theme::dim()),
            ],
        )];
    }
    let active = badges::active_session(row, policy).map(|session| session.id.as_str());
    let mut sessions = row.sessions.iter().collect::<Vec<_>>();
    sessions.sort_by_key(|session| Some(session.id.as_str()) != active);
    sessions
        .into_iter()
        .map(|session| full(&session.harness, session_spans(session)))
        .collect()
}

fn session_spans(session: &SessionView) -> Spans {
    let state = session.session();
    let color = badges::session_color(&session.harness, &state);
    let now = i64::try_from(now_ms()).ok();
    let mut spans = vec![
        Span::styled(
            format!("{}  ", badges::harness_glyph(&session.harness)),
            theme::fg(color),
        ),
        Span::styled(
            crate::session_state::words_live(&state, session.live, now),
            theme::fg(color),
        ),
    ];
    if !session.name.is_empty() {
        spans.push(Span::styled(" · ", theme::dim()));
        spans.push(Span::styled(session.name.clone(), theme::fg(theme::FG)));
    }
    if let Some(percent) = session.context_percent {
        spans.push(Span::styled(format!(" · {percent}% context"), theme::dim()));
    }
    if session.queued > 0 {
        spans.push(Span::styled(
            format!(" · {} queued", session.queued),
            theme::fg(theme::WARN),
        ));
    }
    spans
}

/// `verb · +N −M (K files) · committed 5m · created 3d · (↑1 ↓2) [↑3 ↓4]`,
/// compacted by priority: the verb is sticky, change state (diff, sync)
/// outranks ages, and `created` drops before `committed`.
fn git_value(row: &BoardRow, width: usize, now: u64) -> Spans {
    let (verb, mut text) = badges::status_verb(row);
    // Name where it landed, using the base the branch line shows.
    if row.busy.is_none()
        && !row.path_missing
        && !row.branch_gone
        && row.git.landed_on == Some(crate::LandingKind::Base)
        && let Some(base) = row_base(row)
    {
        text = format!("merged into {base}");
    }
    let mut segments = vec![Segment::new(
        1,
        vec![glyph_text(verb.glyph, &text, verb.color)],
    )];
    let inspectable = row.busy.is_none() && !row.path_missing;
    if inspectable
        && let Some(diff) = row
            .git
            .diff
            .filter(|diff| diff.added > 0 || diff.removed > 0)
    {
        let counts = vec![
            Span::styled(format!("+{}", diff.added), theme::fg(theme::WARN)),
            Span::raw(" "),
            Span::styled(format!("−{}", diff.removed), theme::fg(theme::ERR)),
        ];
        let mut full = counts.clone();
        if diff.files > 0 {
            full.push(Span::styled(
                format!(
                    " ({} {})",
                    diff.files,
                    if diff.files == 1 { "file" } else { "files" }
                ),
                theme::dim(),
            ));
        }
        segments.push(Segment::new(2, vec![full, counts]));
    }
    if inspectable && let Some(at) = row.git.last_commit_ms {
        let age = age(at, now);
        segments.push(Segment::new(
            3,
            vec![
                vec![Span::styled(format!("committed {age}"), theme::dim())],
                vec![Span::styled(age, theme::dim())],
            ],
        ));
    }
    if inspectable && let Some(at) = row.git.created_ms {
        let age = age(at, now);
        segments.push(Segment::new(
            4,
            // No compact form: a bare `+2h` beside `+2 −0` reads as a diff.
            vec![vec![Span::styled(format!("created {age}"), theme::dim())]],
        ));
    }
    if inspectable {
        let upstream = row
            .git
            .upstream
            .as_ref()
            .map(|_| (row.git.ahead, row.git.behind));
        // A side with no counts says nothing: no upstream, or not read.
        let remote = upstream
            .and_then(|(a, b)| a.zip(b))
            .map(|counts| sync_group("(", ")", counts));
        let base = row
            .git
            .base_ahead
            .zip(row.git.base_behind)
            .map(|counts| sync_group("[", "]", counts));
        let modes = match (remote, base) {
            (Some(remote), Some(base)) => {
                let mut both = remote.clone();
                both.push(Span::raw(" "));
                both.extend(base);
                vec![both, remote]
            }
            (Some(one), None) | (None, Some(one)) => vec![one],
            (None, None) => Vec::new(),
        };
        if !modes.is_empty() {
            segments.push(Segment::new(2, modes));
        }
    }
    fit_segments(segments, width)
}

/// `(↑a ↓b)`: ahead warns, behind errs, zero is dim.
fn sync_group(open: &str, close: &str, (ahead, behind): (u32, u32)) -> Spans {
    if ahead == 0 && behind == 0 {
        return vec![Span::styled(format!("{open}↑0 ↓0{close}"), theme::dim())];
    }
    let mut spans = vec![Span::styled(open.to_owned(), theme::dim())];
    if ahead > 0 {
        spans.push(Span::styled(format!("↑{ahead}"), theme::fg(theme::WARN)));
    }
    if ahead > 0 && behind > 0 {
        spans.push(Span::raw(" "));
    }
    if behind > 0 {
        spans.push(Span::styled(format!("↓{behind}"), theme::fg(theme::ERR)));
    }
    spans.push(Span::styled(close.to_owned(), theme::dim()));
    spans
}

/// Cells a block's glyph slot takes; its wrapped header and its file list
/// both start past it.
const HANG: usize = 3;

/// `glyph  text`, wrapped so continuation lines start under the text.
fn hanging_header(badge: badges::Badge, text: &str, width: usize) -> Vec<Line<'static>> {
    wrap(text, width.saturating_sub(HANG))
        .into_iter()
        .enumerate()
        .map(|(index, line)| {
            let line = if index == 0 {
                format!("{}  {line}", badge.glyph)
            } else {
                format!("{:HANG$}{line}", "")
            };
            Line::styled(line, theme::fg(badge.color))
        })
        .collect()
}

/// The rebase lifecycle as a block: restacking, mid-rebase, or a branch
/// that will not rebase cleanly onto its base (with the clashing files).
fn rebase_block(row: &BoardRow, policy: &DisplayPolicy, width: usize) -> Vec<Line<'static>> {
    let session_state = badges::row_session_activity(row, policy).map(|(_, state)| state);
    let Some(badge) = badges::rebase_badge(row, session_state.as_ref()) else {
        return Vec::new();
    };
    let header = |text: String| hanging_header(badge, &text, width);
    let files = |files: &[String], lines: &mut Vec<Line<'static>>| {
        for file in files.iter().take(MAX_CONFLICT_FILES) {
            lines.push(Line::styled(
                format!(
                    "{:HANG$}{}",
                    "",
                    truncate_start(file, width.saturating_sub(HANG))
                ),
                theme::dim(),
            ));
        }
        if files.len() > MAX_CONFLICT_FILES {
            lines.push(Line::styled(
                format!("   +{} more", files.len() - MAX_CONFLICT_FILES),
                theme::dim(),
            ));
        }
    };
    if let Some(busy) = row.busy.as_ref().filter(|busy| busy.op == "restack") {
        let phase = if busy.label.is_empty() {
            "running"
        } else {
            busy.label.as_str()
        };
        return header(format!("Restacking ({phase})"));
    }
    if row.git.rebasing || !row.git.conflict_files.is_empty() {
        let mut lines =
            header("Mid-rebase: resolve and continue in this worktree (/restack)".into());
        files(&row.git.conflict_files, &mut lines);
        return lines;
    }
    let base = row_base(row).unwrap_or("its base");
    let base = base.strip_prefix("origin/").unwrap_or(base);
    let resolving = badge.glyph != glyphs::CONFLICT;
    let head = if resolving {
        format!("Resolving conflict with {base} in the session")
    } else {
        format!("Won't rebase cleanly onto {base}")
    };
    let conflicts = row.git.base_conflicts.as_deref().unwrap_or_default();
    let count = conflicts.len();
    let mut lines = header(format!(
        "{head} · {count} conflicting file{}",
        if count == 1 { "" } else { "s" }
    ));
    files(conflicts, &mut lines);
    lines
}

/// The worktree holds more than its own pull request: the other branches
/// its checkout has been on that carry, or may carry, one with no row.
fn other_prs_block(row: &BoardRow, width: usize) -> Vec<Line<'static>> {
    let others: Vec<String> = row
        .other_prs
        .iter()
        .filter(|other| other.unsettled())
        .map(crate::OtherPrView::label)
        .collect();
    if others.is_empty() {
        return Vec::new();
    }
    wrap(
        &format!(
            "{} Holds more than one PR: also {}",
            glyphs::PAUSE,
            others.join(", ")
        ),
        width,
    )
    .into_iter()
    .map(|line| Line::styled(line, theme::fg(theme::WARN)))
    .collect()
}

/// The PR's human conversation, newest first, then a count of unresolved
/// review threads whose bodies are not inlined.
fn comment_lines(pr: &PrPresentation, width: usize) -> Vec<Line<'static>> {
    let mut lines = Vec::new();
    for comment in &pr.comments {
        lines.push(Line::default());
        let mut meta = vec![Span::styled(
            format!("@{}", comment.author),
            Style::new().fg(theme::FG).add_modifier(Modifier::BOLD),
        )];
        if let Some(age) = &comment.age {
            meta.push(Span::styled(format!(" · {age} ago"), theme::dim()));
        }
        lines.push(fit_line(meta, width));
        lines.extend(
            wrap(comment.body.trim(), width)
                .into_iter()
                .map(|line| Line::styled(line, theme::fg(theme::FG))),
        );
    }
    if pr.unresolved_threads > 0 {
        lines.push(Line::default());
        lines.push(Line::styled(
            format!(
                "+{}{} unresolved {}",
                pr.unresolved_threads,
                if pr.unresolved_threads_more {
                    " or more"
                } else {
                    ""
                },
                if pr.unresolved_threads == 1 && !pr.unresolved_threads_more {
                    "thread"
                } else {
                    "threads"
                }
            ),
            theme::dim(),
        ));
    }
    lines
}

// ---------------------------------------------------------------------------
// Work status

/// The status banner and the owed block for tests that read them without a
/// pane width.
#[cfg(test)]
pub(crate) fn work_status_lines(row: &BoardRow) -> Vec<Line<'static>> {
    let mut lines = work_status_block(row, 200);
    lines.extend(owes_block(row, &Times::new(), 200));
    lines
}

/// Full-width status banner: the header, then the note behind its rail.
/// What the row owes is listed after the facts ([`owes_block`]); the
/// header only counts it.
fn work_status_block(row: &BoardRow, width: usize) -> Vec<Line<'static>> {
    let header = status_header(row);
    let mut lines = header
        .as_ref()
        .map(|(items, _)| wrap_items(items.clone(), width))
        .unwrap_or_default();
    if let Some((_, color)) = header
        && let Some(note) = row
            .work
            .as_ref()
            .and_then(|work| work.record.as_ref())
            .and_then(|record| record.note.as_deref())
    {
        lines.extend(note_lines(note, color, width));
    }
    lines
}

/// The one list of what the row owes, then the watches that only tell the
/// person. Always in full: nothing folds, the pane scrolls.
#[cfg(test)]
fn owes_block(row: &BoardRow, times: &Times, width: usize) -> Vec<Line<'static>> {
    owes_block_with(row, times, width, false)
}

/// [`owes_block`]; `all` (`V`) lists every notification with its whole
/// headline instead of the first few, each cut to its line.
fn owes_block_with(row: &BoardRow, times: &Times, width: usize, all: bool) -> Vec<Line<'static>> {
    let mut lines = owes_lines(row, times, width);
    let notify = notify_lines_with(row, times, width, all);
    // A spaced list keeps the watches that only tell apart from it too.
    if !notify.is_empty() && lines.iter().any(|line| line.spans.is_empty()) {
        lines.push(Line::default());
    }
    lines.extend(notify);
    lines
}

/// The banner's first line, as the items its ` · ` separators join, and its
/// color. A landed row reads from where it stands with what it owes; until
/// then the asserted state and the gate say where the row is.
fn status_header(row: &BoardRow) -> Option<(Vec<Spans>, ratatui::style::Color)> {
    let work = row.work.as_ref();
    let record = work.and_then(|work| work.record.as_ref());
    let effective = work.and_then(|work| work.effective_state);
    let derived = work.is_some_and(|work| work.derived);
    let (glyph, text, color) = match row.owed_phase {
        Some(phase) => phase_header(phase, row.owed_block, &row.owes),
        None => {
            let (work, effective) = (work?, effective?);
            // A gate outlives a change of state: a row gated while it is
            // still being worked on reads as `wt status` and `wt fleet` say
            // it, blocked, with the state beside it.
            let gated = record
                .and_then(|record| record.blocked_on.as_deref())
                .is_some_and(|gate| !gate.is_empty());
            if work.blocked || (gated && !derived) {
                let state = record.map_or(effective, |record| record.state);
                (
                    glyphs::OWED_GATE,
                    format!("blocked · {}", state.as_str()),
                    theme::WARN,
                )
            } else if derived {
                (
                    banner_glyph(effective),
                    format!("{} · live", effective.as_str()),
                    badges::work_state_color(effective),
                )
            } else {
                (
                    banner_glyph(effective),
                    effective.as_str().to_owned(),
                    badges::work_state_color(effective),
                )
            }
        }
    };
    // A babysat row wears the carriage its list marker does, in the
    // status colour.
    let glyph = if row.owed_phase.is_none() && badges::babysitting(row) {
        glyphs::BABY
    } else {
        glyph
    };
    let phase = vec![
        Span::styled(format!("{glyph} "), theme::fg(color)),
        Span::styled(text, theme::bold(color)),
    ];
    // A landed row that asks for a person leads with the ask, in the red
    // its marker wears: what it owes follows, and a green `done` must not
    // be the first thing read on a row that waits on someone.
    let asks = badges::LandedNeed::of(row) == Some(badges::LandedNeed::Human);
    let (mut header, color) = if asks {
        let red = badges::LandedNeed::Human.color();
        let state = WorkState::NeedsHuman;
        let text = if derived {
            format!("{} · live", state.as_str())
        } else {
            state.as_str().to_owned()
        };
        let ask = vec![
            Span::styled(format!("{} ", banner_glyph(state)), theme::fg(red)),
            Span::styled(text, theme::bold(red)),
        ];
        (vec![ask, phase], red)
    } else {
        (vec![phase], color)
    };
    // Someone is still at work on a landed row.
    if row.owed_phase.is_some()
        && let Some(state @ (WorkState::Working | WorkState::Review)) = effective
    {
        header.push(vec![Span::styled(
            state.as_str(),
            theme::fg(badges::work_state_color(state)),
        )]);
    }
    // The review stamp trails the line, hollow once the head has moved.
    let stamp = badges::stamp(row).map(|(stamp, current)| {
        let glyph = if current {
            crate::glyphs::STAR
        } else {
            crate::glyphs::STAR_OUTLINE
        };
        vec![Span::styled(
            format!("{glyph}  {}", stamp.skill),
            theme::dim(),
        )]
    });
    // What a landed row owes is all it has left to say: the claim's risk
    // and age were about a merge that has happened.
    if row.owed_phase.is_some() {
        header.extend(stamp);
        return Some((header, color));
    }
    if let Some(risk) = record.and_then(|record| record.risk) {
        header.push(vec![
            Span::styled("risk ", theme::dim()),
            Span::styled(risk.as_str(), theme::fg(badges::risk_color(risk))),
        ]);
    }
    if let Some(age) = work
        .and_then(|work| work.age.as_ref())
        .filter(|_| !derived || record.is_some())
    {
        header.push(vec![Span::styled(format!("{age} ago"), theme::dim())]);
    }
    if work.is_some_and(|work| work.stale == Some(true)) && !derived {
        header.push(vec![Span::styled("commits since", theme::fg(theme::WARN))]);
    }
    // The list itself is below the facts: say that there is one.
    if !row.owes.is_empty() {
        header.push(vec![Span::styled(
            format!("owes {}", row.owes.len()),
            theme::dim(),
        )]);
    }
    header.extend(stamp);
    Some((header, color))
}

/// A landed row's header: that something is due and how much, what it
/// waits on and how much it owes, or that it is done.
fn phase_header(
    phase: wt_core::OwedPhase,
    block: Option<crate::OwedBlock>,
    owes: &[OwedView],
) -> (&'static str, String, ratatui::style::Color) {
    let overdue = owes.iter().any(|item| item.overdue);
    match phase {
        // The list right below says what is due; the header counts.
        wt_core::OwedPhase::Due => {
            let due = owes.iter().filter(|item| item.due()).count();
            let waiting = owes.len() - due;
            let text = match (due, waiting) {
                (0 | 1, 0) => "due".to_owned(),
                (0 | 1, _) => format!("due · {waiting} waiting"),
                (_, 0) => format!("{due} due"),
                _ => format!("{due} due · {waiting} waiting"),
            };
            (
                glyphs::OWED_DUE,
                text,
                if overdue { theme::ERR } else { theme::WARN },
            )
        }
        wt_core::OwedPhase::Waiting => {
            // What it waits on, as the list's blocks name it; the items
            // below say the rest.
            let what = block.map_or("waiting", waiting_words);
            (
                glyphs::OWED_CLOCK,
                format!("{what} · {} owed", owes.len()),
                if overdue { theme::ERR } else { theme::FG_MID },
            )
        }
        wt_core::OwedPhase::Done => (glyphs::OWED_DONE, "done".to_owned(), theme::OK),
    }
}

/// What a landed row with nothing due waits on, as its header and the
/// Landed block's pane both name it.
fn waiting_words(block: crate::OwedBlock) -> &'static str {
    match block {
        crate::OwedBlock::WaitingStaging => "waiting for staging",
        crate::OwedBlock::WaitingProduction => "waiting for production",
        crate::OwedBlock::Scheduled => "scheduled",
        crate::OwedBlock::WaitingOther => "waiting on other work",
        crate::OwedBlock::Due | crate::OwedBlock::Done => "waiting",
    }
}

/// A condition's words, with a time in the controller's clock when it
/// labelled the instant and the host's otherwise.
fn instant_text(cond: &WatchConditionView, times: &Times) -> String {
    cond.at_ms
        .and_then(|at_ms| stamp_text(at_ms, times))
        .unwrap_or_else(|| cond.text.clone())
}

/// An instant as the owed list's "when" names it (`10:32PM`, `Fri 06:12PM`),
/// so a time reads the same on every line of the pane.
fn stamp_text(at_ms: u64, times: &Times) -> Option<String> {
    times.get(&at_ms).map(|stamp| match stamp.day.as_str() {
        _ if !stamp.terse.is_empty() => stamp.terse.clone(),
        "today" => stamp.clock.clone(),
        day @ ("tomorrow" | "yesterday") => format!("{} {day}", stamp.clock),
        day => format!("{day} {}", stamp.clock),
    })
}

/// One condition: a mark for whether it holds, its words, how far off a
/// time is, and dimly why it cannot be read. A lone time needs no mark.
fn condition_spans(cond: &WatchConditionView, times: &Times, marked: bool) -> Spans {
    let mut spans = condition_words(cond, times, marked);
    if let Some(reason) = cond.reason.as_deref().filter(|reason| !reason.is_empty()) {
        spans.push(Span::styled(format!(" ({reason})"), theme::dim()));
    }
    spans
}

/// [`condition_spans`] without the reason, for a line that says it elsewhere.
fn condition_words(cond: &WatchConditionView, times: &Times, marked: bool) -> Spans {
    let (mark, color) = match cond.state {
        WatchTruth::Holds => ("✓", theme::OK),
        WatchTruth::NotYet => (glyphs::OWED_WAITING, theme::FG_DIM),
        WatchTruth::Unknown => (glyphs::OWED_UNKNOWN, theme::WARN),
    };
    let mut spans = Vec::new();
    if marked {
        // No-break, so a wrap never strands the mark. The words themselves
        // wrap: a long condition kept whole would be cut instead.
        spans.push(Span::styled(format!("{mark}\u{a0}"), theme::fg(color)));
    }
    spans.push(Span::styled(
        instant_text(cond, times),
        theme::fg(theme::FG_MID),
    ));
    if let Some(due_in) = cond
        .due_in
        .as_deref()
        .filter(|_| cond.state == WatchTruth::NotYet)
    {
        spans.push(Span::styled(format!(" (in\u{a0}{due_in})"), theme::dim()));
    }
    spans
}

fn conditions_spans(conditions: &[WatchConditionView], times: &Times, marked: bool) -> Spans {
    let mut spans = Vec::new();
    for (index, cond) in conditions.iter().enumerate() {
        if index > 0 {
            spans.push(Span::styled(" and ", theme::dim()));
        }
        spans.extend(condition_spans(cond, times, marked));
    }
    spans
}

/// Whether the conditions are one instant and nothing else: that reads "at
/// 05:00PM" where anything else reads "when merged".
fn timed(conditions: &[WatchConditionView]) -> bool {
    matches!(conditions, [only] if only.at_ms.is_some())
}

/// That a met item is being delivered, or is held while automations are
/// paused.
fn delivery_tail(met: bool, held: bool) -> Option<Span<'static>> {
    if met && held {
        Some(Span::styled(
            " ·\u{a0}held:\u{a0}automations\u{a0}paused",
            theme::fg(theme::WARN),
        ))
    } else if met {
        Some(Span::styled(" ·\u{a0}delivering", theme::fg(theme::OK)))
    } else {
        None
    }
}

/// A headline cut to what is left of the line after `used` cells and the
/// `suffix`, so an item stays on one line wherever it can.
fn headline_span(
    headline: &str,
    used: usize,
    suffix: usize,
    width: usize,
    color: ratatui::style::Color,
) -> Span<'static> {
    let left = width.saturating_sub(used + suffix);
    // With no room worth using the line wraps anyway, and a wrapped line
    // may as well say the whole thing.
    let room = if left < OWED_HEADLINE_MIN_CELLS {
        OWED_HEADLINE_CELLS
    } else {
        left.min(OWED_HEADLINE_CELLS)
    };
    Span::styled(truncate_end(headline, room), theme::fg(color))
}

/// The mark an owed item wears: a filled dot once it is due (red when
/// overdue), the gate's slash, a question mark while a condition it waits
/// for cannot be read, and a hollow dot while it waits.
fn owed_mark(item: &OwedView) -> (&'static str, ratatui::style::Color) {
    if item.overdue {
        (glyphs::OWED_DUE, theme::ERR)
    } else if item.due() {
        (glyphs::OWED_DUE, theme::WARN)
    } else if item.unreadable() {
        (glyphs::OWED_UNKNOWN, theme::WARN)
    } else if item.kind == wt_core::OwedKind::Gate {
        (glyphs::OWED_GATE, theme::WARN)
    } else {
        (glyphs::OWED_WAITING, theme::FG_DIM)
    }
}

/// The "when" column of an owed item, in as few words as place it:
/// `staging`, `production +7d`, `#3889 merged`, `Fri 06:12PM`, `since 07:34PM`,
/// `before merge`. That an item is due is its mark and color, not a word.
fn owed_label(item: &OwedView, times: &Times) -> String {
    let terse = |at_ms: u64| {
        times
            .get(&at_ms)
            .map(|stamp| stamp.terse.clone())
            .filter(|terse| !terse.is_empty())
    };
    match item.kind {
        wt_core::OwedKind::Gate => "before merge".to_owned(),
        wt_core::OwedKind::Check => item
            .stage
            .map_or("check", wt_core::VerifyStage::as_str)
            .to_owned(),
        wt_core::OwedKind::Step if item.due() => item
            .due_at_ms
            .and_then(terse)
            .or_else(|| item.due_at.clone())
            .map_or_else(|| "due".to_owned(), |at| format!("since {at}")),
        wt_core::OwedKind::Step if item.conditions.is_empty() => item.when.clone(),
        wt_core::OwedKind::Step => item
            .conditions
            .iter()
            .map(|cond| {
                cond.at_ms
                    .and_then(terse)
                    .or_else(|| (!cond.label.is_empty()).then(|| cond.label.clone()))
                    .unwrap_or_else(|| cond.text.clone())
            })
            .collect::<Vec<_>>()
            .join(" & "),
    }
}

/// The one thing the right edge says about an item: that it is overdue,
/// that its deploy is awaited, what closes a due step, how long until a
/// known time, how many steps it has, or that it must precede a release.
fn owed_detail(item: &OwedView) -> Option<(String, ratatui::style::Color)> {
    let dim = |text: String| Some((text, theme::FG_DIM));
    if item.kind == wt_core::OwedKind::Gate {
        // Its own line says what clears it and when.
        return None;
    }
    if item.overdue {
        return Some(("overdue".to_owned(), theme::ERR));
    }
    if item.awaiting_deploy && !item.due() {
        return dim("awaiting deploy".to_owned());
    }
    if item.due() && item.kind == wt_core::OwedKind::Step {
        return item
            .id
            .as_deref()
            .and_then(|id| dim(format!("wt done {id}")));
    }
    let until = item.due_in.as_deref().or(item.not_before_in.as_deref()).or(
        match item.conditions.as_slice() {
            [only] => only.due_in.as_deref(),
            _ => None,
        },
    );
    if let Some(until) = until.filter(|_| !item.due()) {
        return dim(format!("in {until}"));
    }
    let steps = parse_verify_steps(&item.what).1.len();
    if steps > 0 {
        return dim(format!("{steps} step{}", if steps == 1 { "" } else { "s" }));
    }
    if item.before_release {
        return dim(BEFORE_RELEASE.to_owned());
    }
    None
}

const BEFORE_RELEASE: &str = "before release";

/// What else is worth a few dim words after an item's "when": who set it
/// when not the row itself, and how its delivery stands. `detail` is what
/// the right edge already says.
fn owed_tails(item: &OwedView, own: &str, detail: Option<&str>) -> Spans {
    let mut tails = Vec::new();
    if item.kind != wt_core::OwedKind::Step {
        return tails;
    }
    if item.before_release && detail != Some(BEFORE_RELEASE) {
        tails.push(Span::styled(" ·\u{a0}before\u{a0}release", theme::dim()));
    }
    if let Some(by) = item
        .by
        .as_deref()
        .filter(|by| !by.is_empty() && *by != own && *by != "human")
    {
        tails.push(Span::styled(format!(" ·\u{a0}by\u{a0}{by}"), theme::dim()));
    }
    if item.unconfirmed {
        tails.push(Span::styled(
            " ·\u{a0}delivery not confirmed",
            theme::fg(theme::WARN),
        ));
    }
    // Why a condition cannot be read. What a holding one still waits out
    // is the countdown at the right edge.
    for reason in item
        .conditions
        .iter()
        .filter(|cond| cond.state == WatchTruth::Unknown)
        .filter_map(|cond| cond.reason.as_deref())
        .filter(|reason| !reason.is_empty())
    {
        tails.push(Span::styled(format!(" · {reason}"), theme::dim()));
    }
    tails.extend(delivery_tail(item.met, item.held));
    tails
}

/// What clears a gate, as its own line under the gate's text.
fn gate_clears(item: &OwedView, times: &Times) -> Spans {
    let mut spans = Vec::new();
    if item.conditions.is_empty() {
        spans.push(Span::styled("a person clears it", theme::dim()));
        return spans;
    }
    let lone = timed(&item.conditions);
    spans.push(Span::styled(
        if lone { "clears at " } else { "clears when " },
        theme::dim(),
    ));
    spans.extend(conditions_spans(&item.conditions, times, !lone));
    if item.wakes {
        spans.push(Span::styled(", then wakes the session", theme::dim()));
    }
    spans.extend(delivery_tail(item.met, item.held));
    spans
}

/// Too narrow to set `detail` apart beside `head` in `inner` cells, it
/// follows `head` instead.
fn keep_apart(
    detail: &mut Option<(String, ratatui::style::Color)>,
    head: &mut Spans,
    inner: usize,
) {
    if let Some((text, color)) =
        detail.take_if(|(text, _)| inner < text.width() + 2 + OWED_WHEN_MIN_CELLS)
    {
        head.push(Span::styled(" · ", theme::dim()));
        head.push(Span::styled(text, theme::fg(color)));
    }
}

/// Cells a right-aligned detail takes from its line, with its gap.
fn detail_cells(detail: Option<&(String, ratatui::style::Color)>) -> usize {
    detail.map_or(0, |(text, _)| text.width() + 2)
}

/// `detail` at the right edge of the first line, so every countdown and
/// pointer in the pane ends in one column.
fn at_right_edge(
    lines: &mut [Line<'static>],
    detail: Option<(String, ratatui::style::Color)>,
    width: usize,
) {
    if let Some((text, color)) = detail
        && let Some(first) = lines.first_mut()
    {
        let pad = width.saturating_sub(first.width() + text.width());
        first.spans.push(Span::raw(" ".repeat(pad)));
        first.spans.push(Span::styled(text, theme::fg(color)));
    }
}

/// Where an item stands in the block's order: what is due, then what waits
/// for staging, for production, for a known time (soonest first), for
/// anything else, and the merge gate last.
fn owed_rank(item: &OwedView) -> (u8, u64) {
    use crate::OwedBlock;
    if item.kind == wt_core::OwedKind::Gate {
        return (5, 0);
    }
    if item.due() {
        return (0, 0);
    }
    // A host on an older build sends no block: read it from the view.
    let block = item.block.unwrap_or(match (item.next_at_ms, item.stage) {
        (Some(_), _) => OwedBlock::Scheduled,
        (None, Some(wt_core::VerifyStage::Staging)) => OwedBlock::WaitingStaging,
        (None, Some(wt_core::VerifyStage::Production)) => OwedBlock::WaitingProduction,
        (None, None) => OwedBlock::WaitingOther,
    });
    match block {
        OwedBlock::Due => (0, 0),
        OwedBlock::WaitingStaging => (1, 0),
        OwedBlock::WaitingProduction => (2, 0),
        OwedBlock::Scheduled => (3, item.next_at_ms.unwrap_or(u64::MAX)),
        OwedBlock::WaitingOther | OwedBlock::Done => (4, 0),
    }
}

/// One owed item, everything in one column after its mark: its "when" with
/// its one detail at the right edge, all of its text, its numbered steps,
/// and for a gate what clears it.
fn owed_item_lines(item: &OwedView, own: &str, times: &Times, width: usize) -> Vec<Line<'static>> {
    let (glyph, mark_color) = owed_mark(item);
    let gate = item.kind == wt_core::OwedKind::Gate;
    let label_color = if item.due() || gate {
        mark_color
    } else {
        theme::FG_MID
    };
    let inner = width.saturating_sub(OWED_LEAD_CELLS).max(1);
    let indent = || Span::raw(" ".repeat(OWED_LEAD_CELLS));
    let mut detail = owed_detail(item);
    let mut head = vec![Span::styled(
        owed_label(item, times),
        theme::fg(label_color),
    )];
    head.extend(owed_tails(
        item,
        own,
        detail.as_ref().map(|(text, _)| text.as_str()),
    ));
    keep_apart(&mut detail, &mut head, inner);
    let mut lines = wrap_under(
        vec![Span::styled(format!("{glyph} "), theme::fg(mark_color))],
        head,
        width.saturating_sub(detail_cells(detail.as_ref())),
    );
    at_right_edge(&mut lines, detail, width);
    let (preamble, steps) = if gate {
        (item.what.clone(), Vec::new())
    } else {
        parse_verify_steps(&item.what)
    };
    // The first line says what the item is; the author's later lines (a
    // check's why, a prompt's list) recede a step behind it.
    let lead = if gate {
        (theme::WARN, theme::WARN)
    } else if item.due() {
        (theme::FG, theme::FG_MID)
    } else {
        (theme::FG_MID, theme::FG_DIM)
    };
    let sections = if gate {
        vec![(None, preamble)]
    } else {
        split_note_sections(&preamble)
    };
    lines.extend(part_lines(sections, &indent(), mark_color, lead, width));
    lines.extend(step_lines(&steps, item.due(), OWED_LEAD_CELLS, width));
    if gate {
        for line in wrap_at_hyphens(gate_clears(item, times), inner) {
            let mut spans = vec![indent()];
            spans.extend(line.spans);
            lines.push(Line::from(spans));
        }
    }
    lines
}

/// The one list of what the row owes, in [`owed_rank`] order, each item in
/// full. Nothing owed is nothing to list; a landed row's header says it is
/// done.
fn owes_lines(row: &BoardRow, times: &Times, width: usize) -> Vec<Line<'static>> {
    let mut items: Vec<&OwedView> = row.owes.iter().collect();
    items.sort_by_key(|item| owed_rank(item));
    let items: Vec<Vec<Line<'static>>> = items
        .into_iter()
        .map(|item| owed_item_lines(item, &row.slug, times, width))
        .collect();
    // Items that say more than their one line are kept apart by a blank
    // line, so one item's steps never run into the next item's mark. A
    // list of one-liners stays tight.
    let spaced = items.iter().any(|lines| lines.len() > 1);
    let mut lines = Vec::new();
    for (index, item) in items.into_iter().enumerate() {
        if spaced && index > 0 {
            lines.push(Line::default());
        }
        lines.extend(item);
    }
    lines
}

/// [`wrap_spans`] for a line that names things by slug: a long word that
/// does not fit where it falls breaks after a hyphen, instead of leaving
/// the line before it short or being cut.
fn wrap_at_hyphens(spans: Spans, width: usize) -> Vec<Line<'static>> {
    /// Shortest word worth breaking inside.
    const LONG: usize = 16;
    if spans_width(&spans) <= width {
        return vec![Line::from(spans)];
    }
    // Words as wrap_spans reads them: split at spaces, with adjacent spans
    // (a mark and its words) one word.
    let mut words: Vec<Spans> = Vec::new();
    for span in spans {
        for (index, word) in span.content.split(' ').enumerate() {
            if index > 0 || words.is_empty() {
                words.push(Vec::new());
            }
            if !word.is_empty()
                && let Some(fragments) = words.last_mut()
            {
                fragments.push(Span::styled(word.to_owned(), span.style));
            }
        }
    }
    let mut lines = Vec::new();
    let mut current: Spans = Vec::new();
    let mut used = 0;
    for word in words {
        let cells = spans_width(&word);
        let gap = usize::from(used > 0);
        let pieces: Spans = if used + gap + cells <= width || cells < LONG {
            word
        } else {
            word.iter()
                .flat_map(|fragment| {
                    fragment
                        .content
                        .split_inclusive('-')
                        .map(|piece| Span::styled(piece.to_owned(), fragment.style))
                        .collect::<Vec<_>>()
                })
                .collect()
        };
        let whole = pieces.len() == 1 || used + gap + cells <= width;
        for (part, piece) in pieces.into_iter().enumerate() {
            let gap = usize::from(part == 0 && used > 0);
            let needed = if whole && part == 0 {
                cells
            } else {
                piece.content.width()
            };
            if used + gap + needed > width && used > 0 {
                lines.push(Line::from(std::mem::take(&mut current)));
                used = 0;
            } else if gap == 1 {
                current.push(Span::raw(" "));
                used += 1;
            }
            let text = truncate_end(&piece.content, width.saturating_sub(used));
            used += text.width();
            current.push(Span::styled(text, piece.style));
        }
    }
    if !current.is_empty() {
        lines.push(Line::from(current));
    }
    lines
}

/// An item's numbered steps from `indent`, each wrapped under its own text.
fn step_lines(steps: &[String], due: bool, indent: usize, width: usize) -> Vec<Line<'static>> {
    let (head_color, body_color) = if due {
        (theme::WARN, theme::FG_MID)
    } else {
        (theme::FG_DIM, theme::FG_DIM)
    };
    let inner = width.saturating_sub(indent).max(1);
    let mut lines = Vec::new();
    let gutter = steps.len().max(1).to_string().len() + 2;
    for (index, step) in steps.iter().enumerate() {
        for (part, line) in wrap(step, inner.saturating_sub(gutter).max(1))
            .into_iter()
            .enumerate()
        {
            let lead = if part == 0 {
                Span::styled(
                    format!("{:<gutter$}", format!("{}.", index + 1)),
                    theme::fg(head_color),
                )
            } else {
                Span::raw(" ".repeat(gutter))
            };
            let mut spans = vec![Span::raw(" ".repeat(indent)), lead];
            spans.extend(linked(line, theme::fg(body_color)));
            lines.push(Line::from(spans));
        }
    }
    lines
}

/// One dim line per watch that only tells the person. The row does not owe
/// these, so they follow its list instead of sitting in it.
#[cfg(test)]
fn notify_lines(row: &BoardRow, times: &Times, width: usize) -> Vec<Line<'static>> {
    notify_lines_with(row, times, width, false)
}

/// The watches that only tell the person: the row does not owe them.
fn told_watches(row: &BoardRow) -> Vec<&WatchView> {
    let owed = |watch: &WatchView| {
        !watch.id.is_empty()
            && row
                .owes
                .iter()
                .any(|item| item.id.as_deref() == Some(watch.id.as_str()))
    };
    row.watches
        .iter()
        .filter(|watch| watch.does(WatchActionKind::Notify) && !owed(watch))
        .collect()
}

fn notify_lines_with(row: &BoardRow, times: &Times, width: usize, all: bool) -> Vec<Line<'static>> {
    notify_lines_cut(row, times, width, all).0
}

/// The notification lines, and whether `V` would show more: a watch past
/// the first few, or a headline cut to its line.
fn notify_lines_cut(
    row: &BoardRow,
    times: &Times,
    width: usize,
    all: bool,
) -> (Vec<Line<'static>>, bool) {
    let told = told_watches(row);
    let shown = if all { told.len() } else { WATCH_LINES_MAX };
    let mut cut = false;
    let mut lines = Vec::new();
    for watch in told.iter().take(shown) {
        let Some(badge) = badges::watch_badge(std::slice::from_ref(*watch)) else {
            continue;
        };
        // One cell after the bell, so its text starts under the header's.
        let bell = Span::styled(format!("{} ", badge.glyph), theme::fg(badge.color));
        let lone = timed(&watch.conditions);
        let mut spans = vec![Span::styled(
            if lone {
                "tells you at "
            } else {
                "tells you when "
            },
            theme::dim(),
        )];
        // A lone time's countdown ends at the right edge, in the column the
        // owed list's countdowns end in.
        let mut detail = match watch.conditions.as_slice() {
            [only] if lone && only.state == WatchTruth::NotYet => only
                .due_in
                .as_ref()
                .map(|due_in| (format!("in {due_in}"), theme::FG_DIM)),
            _ => None,
        };
        if detail.is_some() {
            spans.push(Span::styled(
                instant_text(&watch.conditions[0], times),
                theme::fg(theme::FG_MID),
            ));
        } else {
            spans.extend(conditions_spans(&watch.conditions, times, !lone));
        }
        let mut suffix = Vec::new();
        if !watch.by.is_empty() && watch.by != row.slug && watch.by != "human" {
            suffix.push(Span::styled(
                format!(" ·\u{a0}by\u{a0}{}", watch.by),
                theme::dim(),
            ));
        }
        suffix.extend(delivery_tail(watch.met, watch.held));
        keep_apart(
            &mut detail,
            &mut suffix,
            width.saturating_sub(bell.content.width()),
        );
        let right = detail_cells(detail.as_ref());
        if let Some(headline) = watch
            .headline
            .as_deref()
            .map(str::trim)
            .filter(|headline| !headline.is_empty())
        {
            let separator = " · ";
            let used = bell.content.width() + spans_width(&spans) + separator.width();
            spans.push(Span::styled(separator, theme::dim()));
            spans.push(if all {
                Span::styled(headline.to_owned(), theme::fg(theme::FG_DIM))
            } else {
                let span = headline_span(
                    headline,
                    used,
                    spans_width(&suffix) + right,
                    width,
                    theme::FG_DIM,
                );
                cut |= span.content != headline;
                span
            });
        }
        spans.extend(suffix);
        let mut watch_lines = wrap_under(vec![bell], spans, width.saturating_sub(right));
        at_right_edge(&mut watch_lines, detail, width);
        lines.extend(watch_lines);
    }
    if told.len() > shown {
        cut = true;
        lines.push(Line::styled(
            format!("  +{} more · V shows all", told.len() - shown),
            theme::dim(),
        ));
    } else if cut {
        lines.push(Line::styled("  V shows whole headlines", theme::dim()));
    }
    (lines, cut)
}

/// Base-font circles center like the note rail's `│`, unlike the Nerd Font
/// dot, so the banner glyph lines up with the rail beneath it.
fn banner_glyph(state: WorkState) -> &'static str {
    if state == WorkState::Todo {
        glyphs::OWED_WAITING
    } else {
        glyphs::OWED_DUE
    }
}

/// The note behind a state-colored rail. Structured `LABEL:` sections line
/// up under a hanging indent; `ASK` wears the rail's colour, `REVERT` reads
/// green when safe and red when not, `OPS: none` recedes, and `UNTESTED`
/// warns.
fn note_lines(note: &str, color: ratatui::style::Color, width: usize) -> Vec<Line<'static>> {
    part_lines(
        split_note_sections(note),
        &Span::styled("│ ", theme::fg(color)),
        color,
        (theme::FG_MID, theme::FG_MID),
        width,
    )
}

/// Labelled parts after `prefix` on every line, each body hanging under
/// one gutter. The unlabelled lead keeps its author's lines: the first in
/// `lead.0`, the rest in `lead.1`. `accent` colours the `ASK` label.
fn part_lines(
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
                let cut = match text[from..].find(line.as_str()) {
                    Some(at) => {
                        let start = from + at;
                        from = start + line.len();
                        head.saturating_sub(start).min(line.len())
                    }
                    None => 0,
                };
                let cut = if line.is_char_boundary(cut) { cut } else { 0 };
                let mut spans = vec![prefix.clone(), lead];
                spans.extend(linked(line[..cut].to_owned(), theme::fg(color)));
                spans.extend(linked(line[cut..].to_owned(), theme::fg(rest)));
                spans.retain(|span| !span.content.is_empty());
                lines.push(Line::from(spans));
            }
        }
    }
    lines
}

/// `text` in `style`, with each web address in it underlined in the link
/// colour; [`render`] makes the ones it finds whole on screen clickable.
fn linked(text: String, style: Style) -> Spans {
    if !text.contains("://") {
        return vec![Span::styled(text, style)];
    }
    let mut spans: Spans = Vec::new();
    let mut plain = String::new();
    for (index, word) in text.split(' ').enumerate() {
        if index > 0 {
            plain.push(' ');
        }
        let url = word.trim_end_matches(['.', ',', ';', ':', ')', '\'', '"']);
        if url.starts_with("https://") || url.starts_with("http://") {
            if !plain.is_empty() {
                spans.push(Span::styled(std::mem::take(&mut plain), style));
            }
            spans.push(Span::styled(url.to_owned(), link_style()));
            plain.push_str(&word[url.len()..]);
        } else {
            plain.push_str(word);
        }
    }
    if !plain.is_empty() {
        spans.push(Span::styled(plain, style));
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

fn link_style() -> Style {
    theme::fg(theme::INFO).add_modifier(Modifier::UNDERLINED)
}

/// Split a note at `IF WRONG:`, `UNTESTED:`, `REVERT:`, `OPS: none`, `ASK:`,
/// `RECOMMEND:` and `WHY:`, where the label starts a word and is followed
/// by whitespace. Text before
/// the first label is the unlabeled lead. What a worktree owes is tracked
/// in its owed list, so any other `OPS` text is prose like the rest.
fn split_note_sections(note: &str) -> Vec<(Option<&'static str>, String)> {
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
fn parse_verify_steps(text: &str) -> (String, Vec<String>) {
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

// ---------------------------------------------------------------------------
// Review requests

fn review_lines(review: &ReviewRequestRow, width: usize) -> Vec<Line<'static>> {
    let mut lines = title_lines(&review.title, None, width);
    lines.push(Line::default());
    let label_width = "branch".len() + 2;
    let value_width = width.saturating_sub(label_width).max(1);
    let row = |label: &str, value: Spans| {
        let mut spans = vec![label_span(label, label_width)];
        spans.extend(value);
        fit_line(spans, width)
    };
    let (glyph, color, state) = if review.draft {
        (glyphs::PR_DRAFT, theme::FG_DIM, "draft")
    } else {
        (glyphs::PR_OPEN, theme::ACCENT_ALT, "ready")
    };
    lines.push(row("state", glyph_text(glyph, state, color)));
    if !review.branch.is_empty() {
        lines.push(row(
            "branch",
            vec![Span::styled(
                truncate_end(&review.branch, value_width),
                theme::fg(theme::FG),
            )],
        ));
    }
    if !review.author.is_empty() {
        lines.push(row(
            "author",
            vec![Span::styled(
                format!("@{}", review.author),
                theme::fg(theme::FG),
            )],
        ));
    }
    if let Some(checks) = badges::check_badge(review.checks) {
        let text = match review.checks {
            CheckState::Pass => "passing",
            CheckState::Fail => "failing",
            _ => "pending",
        };
        lines.push(row("checks", glyph_text(checks.glyph, text, checks.color)));
    }
    for (index, detail) in review.details.iter().enumerate() {
        for (part, line) in wrap(detail, value_width).into_iter().enumerate() {
            let label = if index == 0 && part == 0 { "info" } else { "" };
            lines.push(row(
                label,
                vec![Span::styled(line, theme::fg(theme::FG_MID))],
            ));
        }
    }
    lines.push(Line::default());
    lines.push(Line::styled(truncate_end(&review.url, width), theme::dim()));
    lines.push(Line::styled(
        truncate_end("w checkout · p open PR · d dismiss", width),
        theme::dim(),
    ));
    lines
}

// ---------------------------------------------------------------------------
// Folded sections

/// A section header's pane is a roll call: the counts of its rows, one line
/// per row (its marker, its title and the one status the section is about),
/// and the keys. `height` is the pane's content height; when it is short
/// the pane gives up, in order, the facts line, its blank lines and the
/// counts before it shows no row, and rows past what fits fold into a
/// `+N more` line. With `expanded` (`V`) each row that has something to
/// add says it beneath itself in full ([`row_notes`]) and the pane scrolls.
fn section_lines(
    section: &BoardSection,
    model: &Model,
    width: usize,
    height: usize,
) -> Vec<Line<'static>> {
    if section.key == crate::LANDED_SECTION {
        return landed_lines(section, model, width, height);
    }
    let board = &model.board;
    let policy = &board.display;
    let expanded = model.details_expanded;
    let members: Vec<&BoardRow> = section
        .rows
        .iter()
        .filter_map(|&index| board.rows.get(index))
        .collect();
    let count_lines = summary_lines(height);
    let (states, facts) = section_summary(&members, policy, width, count_lines);
    let rows = members.len().max(1);
    let mut layout = section_layout(rows, states.len(), facts.len(), height);
    if expanded {
        // Every row and its notes are drawn and the pane scrolls; the head
        // stays what a pane this short keeps, so the notes start in view.
        layout.room = usize::MAX;
    }
    // A short pane that drops the facts still says what is blocked on you.
    let blocked = if layout.facts {
        Vec::new()
    } else {
        blocked_items(&members)
    };
    let shown = fold_rows(rows, layout.room).min(members.len());
    let mut lines = Vec::new();
    if layout.states {
        lines.extend(states);
    }
    if layout.facts {
        lines.extend(facts);
    }
    if layout.gaps && !lines.is_empty() {
        lines.push(Line::default());
    }
    if members.is_empty() {
        lines.push(Line::styled("no worktrees", theme::dim()));
    }
    let shown_rows = &members[..shown];
    let row_lines = member_lines(shown_rows, policy, width);
    let times = &board.history_times;
    for (row, line) in shown_rows.iter().zip(row_lines) {
        lines.push(line);
        if expanded {
            lines.extend(row_note_lines(&row_notes(row, times), width));
        }
    }
    let mut blocked = Some(blocked).filter(|items| !items.is_empty());
    if shown < members.len() {
        let mut more = vec![Span::styled(
            format!("+{} more", members.len() - shown),
            theme::dim(),
        )];
        for item in blocked.take().into_iter().flatten() {
            more.push(Span::styled(" · ", theme::dim()));
            more.extend(item);
        }
        lines.push(fit_line(more, width));
    }
    if layout.gaps {
        lines.push(Line::default());
    }
    let notes = members.iter().any(|row| !row_notes(row, times).is_empty());
    let keys = section_keys(section, &members, false, notes.then_some(expanded));
    // The counts of what is blocked go on the key line, which is always on
    // screen, when no other line on screen says them: every row fits but the
    // facts did not, or the notes scroll past the pane's height.
    let overflows = expanded && lines.len() + 1 + usize::from(height > 3) > height;
    let counts = if expanded {
        overflows.then(|| blocked_items(&members))
    } else {
        blocked
    }
    .unwrap_or_default();
    lines.push(key_line_with(&keys, counts, width));
    lines
}

/// Cells the Landed pane's landing-age column takes: a gap and the age.
const LANDED_AGE_CELLS: usize = 5;
/// Narrowest pane that keeps the landing-age column.
const LANDED_AGE_MIN_WIDTH: usize = 56;

/// The Landed block's pane: the counts its header shows, then its rows as
/// the block draws them ([`super::list::landed_row_lines`]: prefix, title,
/// what each waits for, glyphs) under a heading for what they need, most
/// urgent first, each with how long ago it landed. What sets it apart from
/// the block is what a person deciding what to act on or clean up asks:
/// the done group says how many `c` would remove, and a done row `c` would
/// keep says why beneath it. A short pane gives up those reasons, then the
/// headings (the rows then run most urgent first in one list), then folds
/// rows into `+N more`, as other section panes do; `V` adds what each row
/// owes beneath it and the pane scrolls.
fn landed_lines(
    section: &BoardSection,
    model: &Model,
    width: usize,
    height: usize,
) -> Vec<Line<'static>> {
    let board = &model.board;
    let times = &board.history_times;
    let expanded = model.details_expanded;
    let mut members: Vec<&BoardRow> = section
        .rows
        .iter()
        .filter_map(|&index| board.rows.get(index))
        .collect();
    let group_of = |row: &BoardRow| {
        landed_kind(row).map_or(LANDED_GROUPS.len(), |kind| {
            LANDED_GROUPS
                .iter()
                .position(|candidate| *candidate == kind)
                .unwrap_or(LANDED_GROUPS.len())
        })
    };
    // Grouped by what each needs; inside a group, by what it waits in and
    // then in the block's landing order.
    members.sort_by_key(|row| (group_of(row), landed_rank(row)));
    let states = landed_summary(&members, &board.display, width, summary_lines(height));
    let mut layout = section_layout(members.len().max(1), states.len(), 0, height);
    if expanded {
        layout.room = usize::MAX;
    }

    let ages = width >= LANDED_AGE_MIN_WIDTH;
    let row_width = if ages {
        width - LANDED_AGE_CELLS
    } else {
        width
    };
    let now = now_ms();
    let rows: Vec<Line<'static>> = super::list::landed_row_lines(model, &members, row_width)
        .into_iter()
        .zip(&members)
        .map(|(line, row)| {
            // The list never draws a pane this narrow; the pane may be.
            let mut line = fit_line(line.spans, row_width);
            if ages {
                let age = row
                    .git
                    .landed_at_ms
                    .map(|at| super::text::age(at, now))
                    .unwrap_or_default();
                let used = line.width();
                line.spans.push(Span::styled(
                    format!(
                        "{}{age:>w$}",
                        " ".repeat(row_width.saturating_sub(used)),
                        w = LANDED_AGE_CELLS
                    ),
                    theme::dim(),
                ));
            }
            line
        })
        .collect();
    // Why `c` keeps a done row, beneath it.
    let kept: Vec<Option<String>> = members
        .iter()
        .map(|row| {
            (landed_kind(row) == Some(3))
                .then(|| crate::cleanup::kept_phrase(board, row))
                .flatten()
        })
        .collect();
    let mut groups: Vec<(usize, Vec<usize>)> = Vec::new();
    for (index, row) in members.iter().enumerate() {
        let group = group_of(row);
        match groups.last_mut() {
            Some((last, indexes)) if *last == group => indexes.push(index),
            _ => groups.push((group, vec![index])),
        }
    }
    let notes = kept.iter().flatten().count();
    let headings = groups.len();
    let grouped = members.len() + headings <= layout.room;
    let with_reasons = grouped && members.len() + headings + notes <= layout.room;

    let mut lines = Vec::new();
    if layout.states {
        lines.extend(states);
    }
    if layout.gaps && !lines.is_empty() {
        lines.push(Line::default());
    }
    if members.is_empty() {
        lines.push(Line::styled("no worktrees", theme::dim()));
    }
    // Under the title, as the block's rows draw their prefix.
    let indent = badges::prefix_cells(
        super::list::shows_ids(row_width) && board.rows.iter().any(|row| row.number.is_some()),
    );
    let row_extras = |lines: &mut Vec<Line<'static>>, index: usize, reasons: bool| {
        if reasons && let Some(phrase) = &kept[index] {
            lines.extend(wrap_under(
                vec![Span::raw(" ".repeat(indent))],
                vec![Span::styled(format!("kept: {phrase}"), theme::dim())],
                width,
            ));
        }
        if expanded {
            lines.extend(row_note_lines(&row_notes(members[index], times), width));
        }
    };
    if grouped {
        for (position, (group, indexes)) in groups.iter().enumerate() {
            let mut heading = landed_heading(*group, indexes, &members, &kept);
            // The age column says what it is once, on the first heading.
            let label = "landed";
            let used = spans_width(&heading);
            if ages && position == 0 && used + 1 + label.len() <= width {
                heading.push(Span::raw(" ".repeat(width - used - label.len())));
                heading.push(Span::styled(label, theme::dim()));
            }
            lines.push(fit_line(heading, width));
            for &index in indexes {
                lines.push(rows[index].clone());
                row_extras(&mut lines, index, with_reasons);
            }
        }
    } else {
        let shown = fold_rows(members.len(), layout.room).min(members.len());
        for (index, row) in rows.iter().enumerate().take(shown) {
            lines.push(row.clone());
            row_extras(&mut lines, index, false);
        }
        if shown < members.len() {
            lines.push(Line::styled(
                format!("+{} more", members.len() - shown),
                theme::dim(),
            ));
        }
    }
    if layout.gaps {
        lines.push(Line::default());
    }
    let notes = members.iter().any(|row| !row_notes(row, times).is_empty());
    let keys = section_keys(section, &members, true, notes.then_some(expanded));
    lines.push(key_line(&keys, width));
    // A pane narrower than a prefix still draws inside itself.
    lines
        .into_iter()
        .map(|line| fit_line(line.spans, width))
        .collect()
}

/// A group's heading in the Landed pane: what its rows need, in the colour
/// the counts give it, and for the done group how many `c` would remove.
fn landed_heading(
    group: usize,
    indexes: &[usize],
    members: &[&BoardRow],
    kept: &[Option<String>],
) -> Spans {
    let Some(&kind) = LANDED_GROUPS.get(group) else {
        return vec![Span::styled("other", theme::dim())];
    };
    let overdue = indexes
        .iter()
        .any(|&index| members[index].owes.iter().any(|item| item.overdue));
    let (words, color) = match kind {
        0 => ("needs you", badges::LandedNeed::Human.color()),
        1 if overdue => ("due, overdue", theme::ERR),
        1 => ("due", theme::WARN),
        2 => ("waiting", theme::FG_MID),
        3 => ("done", theme::FG_MID),
        4 => ("removal failed", theme::ERR),
        _ => ("removing", theme::FG_MID),
    };
    let mut spans = vec![Span::styled(words, theme::fg(color))];
    if kind == 3 {
        let safe = indexes
            .iter()
            .filter(|&&index| kept[index].is_none())
            .count();
        let said = match safe {
            0 => " · none safe to remove yet".to_owned(),
            safe if safe == indexes.len() => format!(" · all {safe} safe to remove (c)"),
            safe => format!(" · {safe} of {} safe to remove (c)", indexes.len()),
        };
        spans.push(Span::styled(said, theme::dim()));
    }
    spans
}

/// The key line with `counts` after its first two keys (`TAB` and `V`),
/// dropping whole items from the end to fit.
fn key_line_with(keys: &[&str], counts: Vec<Spans>, width: usize) -> Line<'static> {
    if counts.is_empty() {
        return key_line(keys, width);
    }
    let key = |text: &str| vec![Span::styled(text.to_owned(), theme::dim())];
    let lead = keys.len().min(2);
    let items: Vec<Spans> = keys[..lead]
        .iter()
        .map(|text| key(text))
        .chain(counts)
        .chain(keys[lead..].iter().map(|text| key(text)))
        .collect();
    let mut spans: Spans = Vec::new();
    for item in items {
        let separator = usize::from(!spans.is_empty()) * 3;
        if spans_width(&spans) + separator + spans_width(&item) > width {
            break;
        }
        if separator > 0 {
            spans.push(Span::styled(" · ", theme::dim()));
        }
        spans.extend(item);
    }
    if spans.is_empty() {
        return key_line(keys, width);
    }
    Line::from(spans)
}

/// `N blocked on you` with the needs-human marker and `⊘ N gated` with the
/// gated slash, for the rows that wait on the person or on a merge gate.
fn blocked_items(members: &[&BoardRow]) -> Vec<Spans> {
    let asking = members
        .iter()
        .filter(|row| {
            row.work.as_ref().is_some_and(|work| {
                work.effective_state == Some(WorkState::NeedsHuman)
                    && work
                        .record
                        .as_ref()
                        .and_then(|record| record.note.as_deref())
                        .is_some_and(|note| !note.trim().is_empty())
            })
        })
        .count();
    let gated = members
        .iter()
        .filter(|row| {
            row.work
                .as_ref()
                .and_then(|work| work.record.as_ref())
                .and_then(|record| record.blocked_on.as_deref())
                .is_some_and(|gate| !gate.trim().is_empty())
        })
        .count();
    let mut items = Vec::new();
    for (count, glyph, color, words) in [
        (
            asking,
            badges::work_state_glyph(WorkState::NeedsHuman),
            badges::work_state_color(WorkState::NeedsHuman),
            "blocked on you",
        ),
        (gated, glyphs::SLASH, theme::WARN, "gated"),
    ] {
        if count > 0 {
            items.push(vec![
                Span::styled(glyph, theme::fg(color)),
                Span::styled(format!(" {count} {words}"), theme::fg(color)),
            ]);
        }
    }
    items
}

/// What a section pane of `height` keeps above and around its rows, and
/// the lines left for the rows.
#[derive(Debug, PartialEq, Eq)]
struct SectionLayout {
    states: bool,
    facts: bool,
    /// The blank under the counts and the one above the keys.
    gaps: bool,
    room: usize,
}

/// The richest layout that still leaves room for its rows: everything while
/// [`SECTION_ROWS_KEPT`] rows fit, then without the facts, then without
/// the blank lines, then without the counts, each while one row (or the
/// `+N more` line) fits. `rows` is at least one, so a pane always says
/// what it holds.
fn section_layout(rows: usize, states: usize, facts: usize, height: usize) -> SectionLayout {
    // The blank `render` puts on top, and the key line on the bottom row.
    let budget = height.saturating_sub(usize::from(height > 3) + 1);
    // `kept` rows, and a `+N more` line when some stay hidden.
    let rows_lines = |kept: usize| if rows > kept { kept + 1 } else { rows };
    let layouts = [
        (true, true, true, SECTION_ROWS_KEPT),
        (true, false, true, 1),
        (true, false, false, 1),
        (false, false, false, 0),
    ];
    let mut last = None;
    for (with_states, with_facts, gaps, kept) in layouts {
        let head = usize::from(with_states) * states + usize::from(with_facts) * facts;
        let fixed = head + if gaps { usize::from(head > 0) + 1 } else { 0 };
        let layout = SectionLayout {
            states: with_states,
            facts: with_facts,
            gaps,
            room: budget.saturating_sub(fixed),
        };
        if fixed + rows_lines(kept.min(rows)) <= budget {
            return layout;
        }
        last = Some(layout);
    }
    last.unwrap_or(SectionLayout {
        states: false,
        facts: false,
        gaps: false,
        room: 0,
    })
}

/// Rows a short section pane keeps before a `+N more` line, however
/// much the facts would take.
const SECTION_ROWS_KEPT: usize = 5;

/// How many of `rows` a section pane with `room` lines shows: all that
/// fit, or one fewer than fit beside a `+N more` line. With one line it is
/// the `+N more` line; with none, one row is still drawn and the pane
/// scrolls.
fn fold_rows(rows: usize, room: usize) -> usize {
    if rows <= room {
        return rows;
    }
    match room {
        0 => 1.min(rows),
        room => room - 1,
    }
}

/// One thing a row adds beneath itself when the section pane is expanded:
/// a short label in its colour, then the text in full.
pub(crate) struct RowNote {
    label: String,
    color: ratatui::style::Color,
    text: String,
}

/// What `V` shows beneath a row in a section's pane: what holds it up or
/// what it still owes, in full, each in one place. The ask of a
/// needs-human row, the gate a row waits on, why its removal failed, the
/// checks failing on its open PR, and for a landed row each thing it still
/// owes with where. A row with none of these adds nothing; its own pane has
/// the rest (its work note, sessions, history).
pub(crate) fn row_notes(row: &BoardRow, times: &Times) -> Vec<RowNote> {
    let asked = row.work.as_ref().is_some_and(|work| {
        work.effective_state == Some(WorkState::NeedsHuman)
            && work
                .record
                .as_ref()
                .and_then(|record| record.note.as_deref())
                .is_some_and(|note| !note.trim().is_empty())
    });
    let mut notes = Vec::new();
    let mut note = |label: &str, color, text: &str| {
        let text = one_spaced(text);
        if !text.is_empty() {
            notes.push(RowNote {
                label: label.replace(' ', "\u{a0}"),
                color,
                text,
            });
        }
    };
    if let Some(removal) = &row.removal
        && let Some(error) = &removal.error
    {
        note("removal failed", theme::ERR, error);
    }
    if let Some(work) = &row.work
        && let Some(record) = &work.record
    {
        if work.effective_state == Some(WorkState::NeedsHuman)
            && let Some(ask) = record.note.as_deref()
        {
            // The label says what the ask's own label would.
            let ask = ask.trim();
            note("asks", theme::ERR, ask.strip_prefix("ASK:").unwrap_or(ask));
        }
        if let Some(gate) = record.blocked_on.as_deref() {
            note("gate", theme::WARN, gate);
        }
    }
    if let Some(pr) = row.pr.as_ref().filter(|pr| pr.is_open())
        && pr.checks == CheckState::Fail
        && !pr.failed_checks.is_empty()
    {
        note("failing", theme::ERR, &pr.failed_checks.join(", "));
    }
    // Why a live agent is not simply done: an open prompt the work note does
    // not already ask, an error it stopped on, or background work that will
    // start another turn by itself.
    for session in row.sessions.iter().filter(|session| session.live) {
        use wt_core::session_state::ListState;
        let state = session.session();
        let shows = match state.list_state() {
            ListState::AwaitingUser => !asked,
            ListState::Errored | ListState::Pending => true,
            _ => false,
        };
        if shows {
            let color = badges::session_color(&session.harness, &state);
            note("agent", color, &crate::session_state::words(&state, None));
        }
    }
    if row.owed_phase.is_some() {
        for item in &row.owes {
            let (_, color) = owed_mark(item);
            // The whole text: a headline is cut to one line by the host.
            let text = if item.what.trim().is_empty() {
                &item.headline
            } else {
                &item.what
            };
            note(&owed_label(item, times), color, text);
        }
    }
    notes
}

/// `notes` under a row's title, each wrapped at the pane's full width.
fn row_note_lines(notes: &[RowNote], width: usize) -> Vec<Line<'static>> {
    let mut lines = Vec::new();
    let inner = width.saturating_sub(MARKER_CELLS).max(1);
    for note in notes {
        let spans = vec![
            Span::styled(note.label.clone(), theme::fg(note.color)),
            Span::raw("  "),
            Span::styled(note.text.clone(), theme::fg(theme::FG_MID)),
        ];
        for line in wrap_spans(spans, inner) {
            let mut spans = vec![Span::raw(" ".repeat(MARKER_CELLS))];
            spans.extend(line.spans);
            lines.push(Line::from(spans));
        }
    }
    lines
}

/// Whether `V` would show more than the details pane shows now at
/// `width`: a section with a row that has notes, or a row whose
/// notifications are capped or cut. `render` records it for the key.
fn expandable(model: &Model, width: usize) -> bool {
    if let Some(row) = model.selected_row() {
        return notify_lines_cut(row, &model.board.history_times, width, false).1;
    }
    if model.selected_review().is_some() {
        return false;
    }
    model.selected_section().is_some_and(|section| {
        section
            .rows
            .iter()
            .filter_map(|&index| model.board.rows.get(index))
            .any(|row| !row_notes(row, &model.board.history_times).is_empty())
    })
}

/// Lines the counts at the top may wrap over before they give up their
/// words: none to spare in a short pane, more as it grows.
fn summary_lines(height: usize) -> usize {
    match height {
        0..12 => 1,
        12..24 => 2,
        _ => 3,
    }
}

/// Where a landed row sorts in its pane: one that asks for a person first,
/// then by the block it waits in, most urgent first, with a failed removal
/// beside what is due and a removal in flight last.
fn landed_rank(row: &BoardRow) -> usize {
    let blocks = crate::OwedBlock::ALL.len();
    match &row.removal {
        Some(removal) if removal.error.is_some() => 1,
        Some(_) => blocks + 2,
        None if super::list::being_removed(row) => blocks + 2,
        // A row that asks for a person leads, whatever it owes.
        None if badges::LandedNeed::of(row) == Some(badges::LandedNeed::Human) => 0,
        None => {
            1 + row.owed_block.map_or(blocks, |block| {
                crate::OwedBlock::ALL
                    .iter()
                    .position(|candidate| *candidate == block)
                    .unwrap_or(blocks)
            })
        }
    }
}

/// One row of a section's pane: the marker the list gives it, its title,
/// and `right` against the right edge. A row on its way out is crossed out
/// as in the list.
fn member_line(
    row: &BoardRow,
    label: &str,
    policy: &DisplayPolicy,
    right: Spans,
    width: usize,
) -> Line<'static> {
    let marker = badges::marker(row, policy);
    let right_cells = spans_width(&right);
    let gap = if right_cells > 0 { MEMBER_GAP } else { 0 };
    // The title takes everything the status columns, flush right as in the
    // list, leave.
    let ids = row.number.is_some() && super::list::shows_ids(width);
    let room = width.saturating_sub(badges::prefix_cells(ids) + gap + right_cells);
    let label = truncate_end(label, room);
    let pad = room.saturating_sub(label.width()) + gap;
    let title = if super::list::being_removed(row) {
        theme::dim().add_modifier(Modifier::CROSSED_OUT)
    } else {
        theme::fg(theme::FG)
    };
    let mut spans = badges::prefix(
        marker.glyph,
        theme::fg(marker.color),
        row.number,
        ids,
        theme::fg(theme::FG_DIM),
    )
    .to_vec();
    spans.extend([Span::styled(label, title), Span::raw(" ".repeat(pad))]);
    spans.extend(right);
    fit_line(spans, width)
}

/// Cells of a row's marker and the gap after it, as in the list.
const MARKER_CELLS: usize = 3;
/// Cells between a row's title and what follows it.
const MEMBER_GAP: usize = 2;
/// Cells a row's title keeps in a narrow pane before the columns beside it
/// give way.
const TITLE_MIN_CELLS: usize = 8;

fn labels(rows: &[&BoardRow]) -> Vec<String> {
    rows.iter().map(|row| super::list::row_label(row)).collect()
}

/// Any other row shows its risk once ready, then the badges the list gives
/// it, each kind in a column of its own so one glyph reads down one column.
fn member_lines(rows: &[&BoardRow], policy: &DisplayPolicy, width: usize) -> Vec<Line<'static>> {
    let risk_cells = rows
        .iter()
        .filter_map(|row| member_risk(row))
        .map(|risk| risk.as_str().len())
        .max()
        .unwrap_or(0);
    let labels = labels(rows);
    let clusters: Vec<_> = rows
        .iter()
        .map(|row| badges::cluster(row, policy))
        .collect();
    // Each kind shown on any row, in the cluster's fixed order, and the
    // cells its widest slot takes.
    let mut columns: Vec<(u8, usize)> = Vec::new();
    for slot in clusters.iter().flatten() {
        match columns.iter_mut().find(|(kind, _)| *kind == slot.kind) {
            Some(column) => column.1 = column.1.max(slot.width()),
            None => columns.push((slot.kind, slot.width())),
        }
    }
    columns.sort_unstable();
    // A narrow pane keeps a title to read: badge columns go from the right,
    // then the risk word, before the title would drop below its minimum.
    let mut risk_cells = risk_cells;
    let right_cells = |risk: usize, columns: &[(u8, usize)]| {
        let badges: usize = columns.iter().map(|(_, cells)| cells).sum();
        risk + badges + usize::from(risk > 0 && badges > 0)
    };
    let room = width.saturating_sub(MARKER_CELLS + MEMBER_GAP + TITLE_MIN_CELLS);
    while right_cells(risk_cells, &columns) > room && columns.pop().is_some() {}
    if right_cells(risk_cells, &columns) > room {
        risk_cells = 0;
    }
    rows.iter()
        .zip(clusters)
        .zip(&labels)
        .map(|((row, slots), label)| {
            let mut right = Vec::new();
            if risk_cells > 0 {
                let risk = member_risk(row);
                let text = risk.map_or("", |risk| risk.as_str());
                right.push(Span::styled(
                    format!("{text:<risk_cells$}"),
                    risk.map_or(theme::dim(), |risk| theme::fg(badges::risk_color(risk))),
                ));
            }
            if risk_cells > 0 && !columns.is_empty() {
                right.push(Span::raw(" "));
            }
            for &(kind, cells) in &columns {
                right.push(match slots.iter().find(|slot| slot.kind == kind) {
                    Some(slot) => slot.span(cells),
                    None => Span::raw(" ".repeat(cells)),
                });
            }
            member_line(row, label, policy, right, width)
        })
        .collect()
}

/// Risk is the merge decision, so a member shows it only once ready.
fn member_risk(row: &BoardRow) -> Option<wt_core::WorkRisk> {
    let work = row.work.as_ref()?;
    (work.effective_state == Some(WorkState::Ready))
        .then(|| work.record.as_ref().and_then(|record| record.risk))
        .flatten()
}

/// Counts as `glyph N word` on one line, then wrapped between items over
/// at most `wrap_lines`, then as `glyph N` alone; only a pane with neither
/// the width nor the height for the words loses them. Ordinary and Landed
/// headers both count through here, so they agree at any size.
fn count_lines(
    pieces: &[(
        &'static str,
        ratatui::style::Color,
        usize,
        String,
        ratatui::style::Color,
    )],
    width: usize,
    wrap_lines: usize,
) -> Vec<Line<'static>> {
    if pieces.is_empty() {
        return Vec::new();
    }
    let item = |(glyph, glyph_color, count, word, text_color): &(_, _, usize, String, _),
                words: bool| {
        let text = if words {
            format!("\u{a0}{count}\u{a0}{word}")
        } else {
            format!("\u{a0}{count}")
        };
        vec![
            Span::styled(*glyph, theme::fg(*glyph_color)),
            Span::styled(text, theme::fg(*text_color)),
        ]
    };
    let one_line = |items: Vec<Spans>, separator: &'static str| {
        let cells = items.iter().map(|item| spans_width(item)).sum::<usize>()
            + separator.width() * (items.len() - 1);
        (cells <= width).then(|| {
            let mut spans = Vec::new();
            for (index, item) in items.into_iter().enumerate() {
                if index > 0 {
                    spans.push(Span::styled(separator, theme::dim()));
                }
                spans.extend(item);
            }
            Line::from(spans)
        })
    };
    let labelled: Vec<Spans> = pieces.iter().map(|piece| item(piece, true)).collect();
    if let Some(line) = one_line(labelled.clone(), " · ") {
        return vec![line];
    }
    let wrapped = wrap_flush(labelled, width);
    if wrapped.len() <= wrap_lines {
        return wrapped;
    }
    let compact: Vec<Spans> = pieces.iter().map(|piece| item(piece, false)).collect();
    if let Some(line) = one_line(compact.clone(), "  ") {
        return vec![line];
    }
    wrap_flush(compact, width)
}

/// [`wrap_items`] with every line flush left: each count leads with its own
/// glyph, so a continuation line has no text to hang under.
fn wrap_flush(items: Vec<Spans>, width: usize) -> Vec<Line<'static>> {
    let mut lines = wrap_items(items, width);
    for line in lines.iter_mut().skip(1) {
        if line
            .spans
            .first()
            .is_some_and(|span| span.content.trim().is_empty())
        {
            line.spans.remove(0);
        }
    }
    lines
}

/// What a row in the Landed block comes to, as its pane counts and groups
/// it: 0 asks for a person, 1 has something due, 2 waits, 3 is done, 4 its
/// removal failed, 5 it is being removed. A row that asks for a person is
/// that alone, whatever it owes.
fn landed_kind(row: &BoardRow) -> Option<usize> {
    if let Some(removal) = &row.removal {
        return Some(if removal.error.is_some() { 4 } else { 5 });
    }
    if super::list::being_removed(row) {
        return Some(5);
    }
    let block = row.owed_block?;
    if badges::LandedNeed::of(row) == Some(badges::LandedNeed::Human) {
        return Some(0);
    }
    Some(match block {
        crate::OwedBlock::Due => 1,
        crate::OwedBlock::Done => 3,
        _ => 2,
    })
}

/// The word each [`landed_kind`] is counted by.
const LANDED_WORDS: [&str; 6] = [
    "needs-human",
    "due",
    "waiting",
    "done",
    "removal failed",
    "removing",
];

/// The order the Landed pane groups kinds in: what needs a person, a failed
/// removal and what is due first; rows on their way out last.
const LANDED_GROUPS: [usize; 6] = [0, 4, 1, 2, 3, 5];

/// The Landed pane counts what its header counts, with the glyphs its rows
/// wear, plus the rows on their way out.
fn landed_summary(
    members: &[&BoardRow],
    policy: &DisplayPolicy,
    width: usize,
    wrap_lines: usize,
) -> Vec<Line<'static>> {
    // Each count wears the marker its rows wear in the list (the merge or
    // production glyph in the colour of what the rows need), taken from
    // its most urgent row: an overdue one, if any, for what is due.
    let kind = landed_kind;
    let mut counts = [0usize; 6];
    let mut marks: [Option<(badges::Badge, bool)>; 6] = [None; 6];
    for row in members {
        let Some(kind) = kind(row) else { continue };
        counts[kind] += 1;
        let overdue = row.owes.iter().any(|item| item.overdue);
        if marks[kind].is_none_or(|(_, was)| overdue && !was) {
            marks[kind] = Some((badges::marker(row, policy), overdue));
        }
    }
    let words = LANDED_WORDS;
    let pieces: Vec<_> = (0..6)
        .filter(|&kind| counts[kind] > 0)
        .filter_map(|kind| {
            let (mark, _) = marks[kind]?;
            // Only what asks for someone, is due or failed is loud in
            // words too.
            let text = if matches!(kind, 0 | 1 | 4) {
                mark.color
            } else {
                theme::FG_MID
            };
            Some((
                mark.glyph,
                mark.color,
                counts[kind],
                words[kind].to_owned(),
                text,
            ))
        })
        .collect();
    count_lines(&pieces, width, wrap_lines)
}

/// The batch view: work states most urgent first, in the colours the
/// markers wear, then risk and the mechanical facts that decide whether
/// the batch can move, with the list's glyph where it has one.
/// Returned as (counts, facts).
fn section_summary(
    members: &[&BoardRow],
    policy: &DisplayPolicy,
    width: usize,
    wrap_lines: usize,
) -> (Vec<Line<'static>>, Vec<Line<'static>>) {
    let rollup = &crate::SectionRollup::of(members);
    // What the rows' clusters show, counted by the same rule that draws them.
    let showing = |shows: fn(&BoardRow, &DisplayPolicy) -> bool| {
        members.iter().filter(|row| shows(row, policy)).count()
    };
    let states: Vec<_> = ranked_states(&rollup.states)
        .map(|entry| match entry.state {
            Some(state) => (
                badges::work_state_glyph(state),
                badges::work_state_color(state),
                entry.count,
                state.as_str().to_owned(),
                theme::FG_DIM,
            ),
            None => (
                glyphs::DOT_OUTLINE,
                theme::FG_DIM,
                entry.count,
                "unset".to_owned(),
                theme::FG_DIM,
            ),
        })
        .collect();
    let lines = count_lines(&states, width, wrap_lines);
    let mut facts: Vec<Spans> = Vec::new();
    // What holds rows up leads the facts: `V` shows each one beneath its
    // row, and the markers (the needs-human dot, the gated slash) say which.
    facts.extend(blocked_items(members));
    for (index, entry) in rollup.risks.iter().enumerate() {
        let lead = if index == 0 { "risk " } else { "" };
        facts.push(vec![Span::styled(
            format!("{lead}{} {}", entry.count, entry.risk.as_str()),
            theme::fg(badges::risk_color(entry.risk)),
        )]);
    }
    let mut fact = |glyph: Option<&'static str>, count: usize, text: &str, color| {
        if count == 0 {
            return;
        }
        facts.push(match glyph {
            Some(glyph) => vec![
                Span::styled(glyph, theme::fg(color)),
                Span::styled(format!("\u{a0}{count} {text}"), theme::fg(color)),
            ],
            None => vec![Span::styled(format!("{count} {text}"), theme::fg(color))],
        });
    };
    if rollup.open_prs > 0 {
        let drafts = if rollup.draft_prs > 0 {
            format!(" ({} draft)", rollup.draft_prs)
        } else {
            String::new()
        };
        fact(
            Some(glyphs::PR_OPEN),
            rollup.open_prs,
            &format!("open{drafts}"),
            theme::FG_DIM,
        );
    }
    fact(
        Some(glyphs::MERGE_QUEUE),
        rollup.queued_prs,
        "queued",
        theme::INFO,
    );
    fact(
        Some(glyphs::CHECK_FAIL),
        rollup.failing_checks,
        "failing",
        theme::ERR,
    );
    fact(
        Some(glyphs::PENCIL),
        rollup.dirty_worktrees.unwrap_or(0),
        "dirty",
        theme::WARN,
    );
    fact(
        Some(glyphs::RESTACK),
        showing(badges::shows_rebasing),
        "rebasing",
        theme::WARN,
    );
    fact(
        Some(glyphs::CONFLICT),
        showing(badges::shows_conflict),
        "conflicting",
        theme::ERR,
    );
    fact(None, rollup.unknown_git, "Git unknown", theme::FG_DIM);
    fact(None, rollup.upstream_ahead, "ahead upstream", theme::FG_DIM);
    fact(
        None,
        rollup.upstream_behind,
        "behind upstream",
        theme::FG_DIM,
    );
    fact(
        None,
        rollup.stale_statuses,
        if rollup.stale_statuses == 1 {
            "stale status"
        } else {
            "stale statuses"
        },
        theme::WARN,
    );
    fact(None, rollup.owed_due, "due", theme::WARN);
    fact(
        None,
        rollup.owed - rollup.owed_due,
        "owed, waiting",
        theme::FG_DIM,
    );
    fact(None, rollup.owed_overdue, "overdue", theme::ERR);
    fact(
        Some(glyphs::PAUSE),
        rollup.paused_automations,
        "paused",
        theme::WARN,
    );
    fact(
        None,
        rollup.needs_attention,
        if rollup.needs_attention == 1 {
            "needs attention"
        } else {
            "need attention"
        },
        theme::WARN,
    );
    let facts = if facts.is_empty() {
        Vec::new()
    } else {
        wrap_items(facts, width)
    };
    (lines, facts)
}

fn one_spaced(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// The keys a section header takes. The Landed block is pinned and named
/// by wt, so rename and move do nothing there.
/// `notes` is whether `V` has something to show, and if so whether it is
/// showing it.
fn section_keys(
    section: &BoardSection,
    members: &[&BoardRow],
    landed: bool,
    notes: Option<bool>,
) -> Vec<&'static str> {
    let fixed = section.owed_block();
    let mut keys = Vec::new();
    if fixed || !section.rows.is_empty() {
        keys.push(if section.folded {
            "TAB expand"
        } else {
            "TAB fold"
        });
        match notes {
            Some(false) => keys.push("V notes"),
            Some(true) => keys.push("V hide notes"),
            None => {}
        }
    }
    if landed && super::list::landed_counts(members)[3] > 0 {
        keys.push("c cleans up");
    }
    if fixed || !section.rows.is_empty() {
        keys.push("y yank");
    }
    if !fixed {
        keys.extend(["L rename", "D delete", "J/K move"]);
    }
    keys
}

/// `keys` joined, dropping whole keys from the end rather than cutting one.
fn key_line(keys: &[&str], width: usize) -> Line<'static> {
    let mut text = String::new();
    for key in keys {
        let next = if text.is_empty() {
            (*key).to_owned()
        } else {
            format!("{text} · {key}")
        };
        if next.width() > width {
            break;
        }
        text = next;
    }
    if text.is_empty() {
        text = truncate_end(keys.first().copied().unwrap_or_default(), width);
    }
    Line::styled(text, theme::dim())
}

/// Summary lines and every row's notes, for tests that read them without a
/// pane width.
#[cfg(test)]
pub(crate) fn section_rollup_lines(members: &[&BoardRow]) -> Vec<Line<'static>> {
    let (mut lines, facts) = section_summary(members, &DisplayPolicy::default(), 200, 1);
    lines.extend(facts);
    for row in members {
        lines.extend(row_note_lines(&row_notes(row, &Times::new()), 200));
    }
    lines
}

/// The rollup's states, most urgent first by the shared section
/// rank (ready, needs-human, needs-testing, review, working, unset, todo,
/// then the terminal states), so the pane and the folded list header agree.
pub(crate) fn ranked_states(
    states: &[crate::WorkStateCount],
) -> impl Iterator<Item = &crate::WorkStateCount> {
    let mut ranked = states.iter().collect::<Vec<_>>();
    ranked.sort_by_key(|entry| wt_core::work_state_rank(entry.state));
    ranked.into_iter()
}

// ---------------------------------------------------------------------------
// Cell-accurate helpers

/// `glyph  text` in one color; the glyph's slot is two cells (see `glyphs`).
/// An empty value: its dash stands where [`glyph_text`] starts its text,
/// so "issue —" lines up with "dev ⊘ not running" below it.
fn no_value() -> Span<'static> {
    Span::styled("   —", theme::dim())
}

fn glyph_text(glyph: &str, text: &str, color: ratatui::style::Color) -> Spans {
    vec![Span::styled(format!("{glyph}  {text}"), theme::fg(color))]
}

fn spans_width(spans: &[Span<'_>]) -> usize {
    spans.iter().map(|span| span.content.width()).sum()
}

/// Clip spans to `width` cells, marking the cut with an ellipsis.
fn fit_line(spans: Spans, width: usize) -> Line<'static> {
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
fn wrap_under(prefix: Spans, spans: Spans, width: usize) -> Vec<Line<'static>> {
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
fn wrap_items(items: Vec<Spans>, width: usize) -> Vec<Line<'static>> {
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
struct Segment {
    tier: u8,
    modes: Vec<Spans>,
    mode: usize,
}

impl Segment {
    fn new(tier: u8, modes: Vec<Spans>) -> Self {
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
fn fit_segments(mut segments: Vec<Segment>, width: usize) -> Spans {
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
mod header_tests;

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use ratatui::{Terminal, backend::TestBackend};
    use wt_core::{WorkRisk, WorkStatusRecord};

    use super::*;
    use crate::{Board, DiffStat, GitPresentation, PrCommentView, TitleSource, WorkPresentation};

    #[test]
    fn pr_line_guide_shrinks_to_its_glyph_then_drops_before_pr_facts() {
        let row = BoardRow {
            pr: Some(PrPresentation {
                number: Some(1234),
                state: Some("OPEN".into()),
                checks: CheckState::Pass,
                ..Default::default()
            }),
            guide: Some(GuideView {
                url: "https://guides.example/g".into(),
                current: Some(false),
            }),
            ..Default::default()
        };
        let policy = DisplayPolicy {
            guides: true,
            ..Default::default()
        };
        let text = |row: &BoardRow, policy: &DisplayPolicy, width| {
            pr_value(row, policy, width)
                .concat()
                .iter()
                .map(|span| span.content.to_string())
                .collect::<String>()
        };
        let book = glyphs::BOOK;
        let wide = text(&row, &policy, 80);
        assert!(wide.contains("#1234") && wide.ends_with(&format!("{book}  guide")));
        let narrow = text(&row, &policy, wide.width() - 2);
        assert!(narrow.contains("checks") && narrow.ends_with(&format!("{book}  ")));
        let tight = text(&row, &policy, narrow.width() - 4);
        assert!(tight.contains("checks") && !tight.contains(book));
        // Off, or shown in its own row, the PR line carries no guide.
        let off = DisplayPolicy::default();
        assert!(!text(&row, &off, 80).contains(book));
        let mut own_row = row.clone();
        own_row.detail_groups.push(PreparedDetailGroup {
            id: "guide".into(),
            ..Default::default()
        });
        assert!(!text(&own_row, &policy, 80).contains(book));
    }

    #[test]
    fn a_pull_request_dropped_from_the_merge_queue_says_why_on_its_line() {
        let why = "removed from the merge queue: merge_conflict";
        let row = BoardRow {
            pr: Some(PrPresentation {
                number: Some(1234),
                state: Some("OPEN".into()),
                checks: CheckState::Pass,
                queue_removal: Some(why.into()),
                ..Default::default()
            }),
            ..Default::default()
        };
        let line = |row: &BoardRow, width| pr_value(row, &DisplayPolicy::default(), width).concat();
        let text = |row: &BoardRow, width| {
            line(row, width)
                .iter()
                .map(|span| span.content.to_string())
                .collect::<String>()
        };
        let wide = line(&row, 100);
        let said = wide
            .iter()
            .find(|span| span.content.contains(why))
            .expect("the reason is on the PR line");
        assert_eq!(said.style.fg, Some(theme::WARN));
        // A narrow pane keeps the fact and drops the reason.
        let narrow = text(&row, 30);
        assert!(
            narrow.contains("removed") && !narrow.contains("merge_conflict"),
            "{narrow}"
        );
        let mut queued = row.clone();
        queued.pr.as_mut().unwrap().queue_removal = None;
        assert!(!text(&queued, 100).contains("removed"));
    }

    #[test]
    fn a_span_that_exactly_fills_the_row_still_marks_the_cut() {
        let line = fit_line(vec![Span::raw("abcd"), Span::raw("ef"), Span::raw("gh")], 6);
        let text: String = line
            .spans
            .iter()
            .map(|span| span.content.as_ref())
            .collect();
        assert_eq!(text, "abcde…");
        assert_eq!(
            fit_line(vec![Span::raw("abcd"), Span::raw("ef")], 6).width(),
            6,
            "a line that fits is untouched"
        );
    }

    fn group(id: &str, lines: &[&str]) -> PreparedDetailGroup {
        PreparedDetailGroup {
            id: id.into(),
            label: id.into(),
            lines: lines.iter().map(|line| (*line).to_owned()).collect(),
            error: None,
        }
    }

    fn row() -> BoardRow {
        BoardRow {
            key: "one".into(),
            slug: "eng-12-fix".into(),
            title: "Fix the flaky login test".into(),
            title_source: TitleSource::Agent,
            branch: "feature/eng-12".into(),
            path: "/very/long/path/to/the/worktrees/eng-12-fix".into(),
            issue_id: Some("ENG-12".into()),
            issue_status: Some("In Progress".into()),
            work: Some(WorkPresentation {
                record: Some(WorkStatusRecord {
                    risk: Some(WorkRisk::Low),
                    note: Some("Lead sentence. OPS: none REVERT: safe".into()),
                    ..WorkStatusRecord::new(WorkState::Ready, "2026-10-09T00:00:00Z")
                }),
                effective_state: Some(WorkState::Ready),
                age: Some("2h".into()),
                ..Default::default()
            }),
            git: GitPresentation {
                tracked_changes: Some(1),
                untracked_files: Some(0),
                upstream: Some("origin/feature/eng-12".into()),
                ahead: Some(2),
                behind: Some(0),
                base_ahead: Some(3),
                base_behind: Some(1),
                diff: Some(DiffStat {
                    files: 2,
                    added: 10,
                    removed: 4,
                }),
                base_conflicts: Some(vec!["src/login.rs".into()]),
                ..Default::default()
            },
            pr: Some(PrPresentation {
                number: Some(42),
                state: Some("OPEN".into()),
                checks: CheckState::Fail,
                failed_checks: vec!["lint".into()],
                comments: vec![PrCommentView {
                    author: "reviewer".into(),
                    body: "Please add a test.".into(),
                    age: Some("3h".into()),
                }],
                unresolved_threads: 2,
                ..Default::default()
            }),
            detail_groups: vec![
                group("branch", &["feature/eng-12", "main"]),
                group("issue", &[]),
                group("pr", &[]),
                group("claude", &[]),
                group("git", &[]),
            ],
            ..Default::default()
        }
    }

    fn screen(row: BoardRow, width: u16, height: u16) -> Vec<String> {
        let mut model = Model {
            board: Arc::new(Board {
                rows: vec![row],
                display: DisplayPolicy {
                    primary_harness: "Codex".into(),
                    ..Default::default()
                },
                ..Default::default()
            }),
            selected: Some(0),
            ..Model::default()
        };
        model.rebuild_items();
        model.selected = Some(0);
        let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
        terminal
            .draw(|frame| render(frame, &mut model, frame.area()))
            .unwrap();
        let buffer = terminal.backend().buffer();
        (0..height)
            .map(|y| {
                (0..width)
                    .map(|x| buffer[(x, y)].symbol().to_owned())
                    .collect::<String>()
            })
            .collect()
    }

    fn find<'a>(lines: &'a [String], needle: &str) -> &'a str {
        lines
            .iter()
            .find(|line| line.contains(needle))
            .unwrap_or_else(|| panic!("{needle:?} missing from:\n{}", lines.join("\n")))
    }

    #[test]
    fn title_carries_its_source_and_the_border_names_the_slug() {
        let lines = screen(row(), 70, 40);
        assert!(lines[0].contains("eng-12-fix"), "{}", lines[0]);
        assert!(!find(&lines, "Fix the flaky login test").contains("(agent)"));
        // A worktree with an ID: the border names it bare, as the list does.
        let numbered = BoardRow {
            number: wt_core::WorktreeId::parse("B4"),
            ..row()
        };
        let marker = badges::marker(&numbered, &DisplayPolicy::default());
        let lines = screen(numbered, 70, 40);
        assert!(
            lines[0].contains(&format!("─ {}B4 eng-12-fix ", marker.glyph)),
            "{}",
            lines[0]
        );
    }

    #[test]
    fn labels_are_right_aligned_in_one_column_with_shared_glyphs() {
        let lines = screen(row(), 70, 40);
        // Widest label "branch" plus one gap: values start at the same cell.
        let branch = find(
            &lines,
            &format!("branch {}  feature/eng-12 → main", glyphs::BRANCH),
        );
        let git = find(&lines, "   git ");
        // Every value's text starts past a glyph, the branch's too.
        assert_eq!(
            branch.find("feature/"),
            git.find("dirty"),
            "{branch}\n{git}"
        );
        let pr = find(&lines, "    pr ");
        let ai = find(&lines, "    ai ");
        let column = |line: &str, label: &str| line.find(label).unwrap() + label.len();
        let start = column(branch, "branch ");
        assert_eq!(column(git, "   git "), start);
        assert_eq!(column(pr, "    pr "), start);
        assert_eq!(column(ai, "    ai "), start);
        assert!(pr.contains(&format!("{}  #42", glyphs::PR_OPEN)), "{pr}");
        assert!(
            pr.contains(&format!("{}  checks: lint", glyphs::CHECK_FAIL)),
            "{pr}"
        );
        assert!(git.contains(&format!("{}  dirty", glyphs::PENCIL)), "{git}");
        assert!(git.contains("+10 −4 (2 files)"), "{git}");
        assert!(git.contains("(↑2) [↑3 ↓1]"), "{git}");
        assert!(ai.contains("primary: Codex · F12 to start"), "{ai}");
        assert!(find(&lines, "issue").contains("#ENG-12 · In Progress"));
    }

    #[test]
    fn work_status_conflicts_and_comments_render_as_blocks() {
        let lines = screen(row(), 70, 40);
        assert!(find(&lines, "● ready").contains("risk low · 2h ago"));
        assert!(find(&lines, "│ Lead sentence.").starts_with("│ │ Lead"));
        assert!(find(&lines, "OPS").contains("OPS     none"));
        assert!(find(&lines, "Won't rebase cleanly onto main").contains("1 conflicting file"));
        assert!(find(&lines, "src/login.rs").contains("   src/login.rs"));
        assert!(find(&lines, "@reviewer").contains("@reviewer · 3h ago"));
        find(&lines, "+2 unresolved threads");
        // A count GitHub cut short is a lower bound.
        let mut more = row();
        more.pr.as_mut().unwrap().unresolved_threads_more = true;
        find(&screen(more, 70, 40), "+2 or more unresolved threads");
    }

    #[test]
    fn a_row_holding_another_pr_says_so_in_warn_colour() {
        let mut holding = row();
        assert!(other_prs_block(&holding, 80).is_empty());
        holding.other_prs = vec![
            crate::OtherPrView {
                branch: "michael/retire-x".into(),
                number: Some(12),
                state: wt_core::OtherPrState::Open,
                draft: true,
            },
            crate::OtherPrView {
                branch: "michael/landed".into(),
                number: Some(9),
                state: wt_core::OtherPrState::Merged,
                draft: false,
            },
            crate::OtherPrView {
                branch: "michael/pushed".into(),
                ..crate::OtherPrView::default()
            },
        ];
        let block = other_prs_block(&holding, 200);
        assert_eq!(block.len(), 1);
        let text = block[0].to_string();
        assert!(
            text.ends_with(
                "Holds more than one PR: also draft #12 on michael/retire-x, michael/pushed (PR unknown)"
            ),
            "{text}"
        );
        assert_eq!(block[0].style.fg, Some(theme::WARN));
        find(&screen(holding, 120, 40), "Holds more than one PR");
    }

    #[test]
    fn conflict_files_keep_their_name_and_headers_wrap_past_the_glyph() {
        let mut clashing = row();
        clashing.git.base_conflicts = Some(vec![
            "crates/app/src/features/authentication/login_form.rs".into(),
        ]);
        let policy = DisplayPolicy::default();
        let text = |lines: Vec<Line<'static>>| -> Vec<String> {
            lines.iter().map(ToString::to_string).collect()
        };
        let block = text(rebase_block(&clashing, &policy, 30));
        assert!(block.iter().all(|line| line.width() <= 30), "{block:?}");
        let file = block.last().unwrap();
        assert!(
            file.starts_with("   …") && file.ends_with("login_form.rs"),
            "{file}"
        );
        // The count is the tail of the header: wrapped, never cut.
        assert!(block.len() > 2, "{block:?}");
        assert!(block[0].starts_with(&format!("{}  Won't", glyphs::CONFLICT)));
        let header = &block[..block.len() - 1];
        assert!(header.join(" ").contains("1 conflicting file"), "{block:?}");
        for line in &header[1..] {
            assert!(
                line.starts_with("   ") && !line.starts_with("    "),
                "{line:?}"
            );
        }

        let mut rebasing = row();
        rebasing.git.base_conflicts = None;
        rebasing.git.rebasing = true;
        rebasing.git.conflict_files = vec!["src/a.rs".into()];
        let block = text(rebase_block(&rebasing, &policy, 30));
        assert!(block[0].contains("  Mid-rebase:"), "{block:?}");
        assert!(block[1].starts_with("   ") && !block[1].starts_with("    "));
        assert_eq!(block.last().unwrap(), "   src/a.rs");
    }

    #[test]
    fn prose_blocks_are_body_gray_not_metadata_gray() {
        let mut prose = row();
        prose.details = vec!["A leftover detail line.".into()];
        prose.sessions = vec![SessionView {
            summary: Some("Session summary prose.".into()),
            ..Default::default()
        }];
        let model = Model {
            board: Arc::new(Board {
                rows: vec![prose],
                ..Default::default()
            }),
            ..Model::default()
        };
        let lines = row_lines(&model.board.rows[0], &model, 60);
        for needle in ["A leftover detail line.", "Session summary prose."] {
            let line = lines
                .iter()
                .find(|line| line.to_string() == needle)
                .unwrap_or_else(|| panic!("{needle} missing"));
            assert_eq!(line.style.fg, Some(theme::FG_MID), "{needle}");
        }
    }

    #[test]
    fn section_facts_agree_in_number() {
        let member = |flagged: bool| BoardRow {
            needs_attention: flagged,
            work: Some(WorkPresentation {
                effective_state: Some(WorkState::Working),
                stale: Some(flagged),
                ..Default::default()
            }),
            ..Default::default()
        };
        let one = section_screen(vec![member(true), member(false)], "manual").join("\n");
        assert!(one.contains("1 stale status · 1 needs attention"), "{one}");
        let two = section_screen(vec![member(true), member(true)], "manual").join("\n");
        assert!(two.contains("2 stale statuses · 2 need attention"), "{two}");
    }

    #[test]
    fn narrow_panes_drop_low_priority_git_segments_first() {
        let lines = screen(row(), 34, 40);
        let git = find(&lines, "   git ");
        // The sticky verb survives; ages and the base counts go first.
        assert!(git.contains(&format!("{}  dirty", glyphs::PENCIL)), "{git}");
        assert!(!git.contains("committed"), "{git}");
        for line in &lines {
            assert_eq!(line.width(), 34);
        }
    }

    #[test]
    fn note_sections_and_verify_steps_parse() {
        let sections =
            split_note_sections("Ships it. OPS: none REVERT: no: migration IF WRONG: 500s");
        assert_eq!(
            sections,
            [
                (None, "Ships it.".to_owned()),
                (Some("OPS"), "none".to_owned()),
                (Some("REVERT"), "no: migration".to_owned()),
                (Some("IF WRONG"), "500s".to_owned()),
            ]
        );
        // What a worktree owes is tracked in its list: the phased labels of
        // older notes are prose, and only "OPS: none" still stands apart.
        let phased = split_note_sections(
            "Ships it.\nOPS BEFORE MERGE: rotate key\nOPS: run the backfill\nREVERT: safe",
        );
        assert_eq!(
            phased,
            [
                (
                    None,
                    "Ships it.\nOPS BEFORE MERGE: rotate key\nOPS: run the backfill".to_owned()
                ),
                (Some("REVERT"), "safe".to_owned()),
            ]
        );
        let rendered: Vec<String> = note_lines("Ships it. OPS: none REVERT: safe", theme::OK, 40)
            .iter()
            .map(ToString::to_string)
            .collect();
        assert_eq!(
            rendered,
            ["│ Ships it.", "│ OPS     none", "│ REVERT  safe"]
        );
        let narrow = note_lines("UNTESTED: the rotation of the key", theme::OK, 12);
        assert!(narrow.iter().all(|line| line.width() <= 12), "{narrow:?}");
        let (preamble, steps) = parse_verify_steps(
            "Check prod after deploy. STEPS: 1. open /health 2. expect 200 within 30s",
        );
        assert_eq!(preamble, "Check prod after deploy.");
        assert_eq!(steps, ["open /health", "expect 200 within 30s"]);
        // A step ending in the next step's number does not start it early.
        let (_, steps) = parse_verify_steps(
            "STEPS: 1. open two tabs 2. expect fewer than 3. 3. switch tabs 4. done",
        );
        assert_eq!(
            steps,
            [
                "open two tabs",
                "expect fewer than 3.",
                "switch tabs",
                "done"
            ]
        );
        let escalation = split_note_sections(
            "ASK:       rotate the secret\nRECOMMEND: rotate it now\nWHY:       it leaked",
        );
        assert_eq!(
            escalation,
            [
                (Some("ASK"), "rotate the secret".to_owned()),
                (Some("RECOMMEND"), "rotate it now".to_owned()),
                (Some("WHY"), "it leaked".to_owned()),
            ]
        );
        let asked = note_lines("ASK: rotate the secret WHY: it leaked", theme::ERR, 40);
        assert_eq!(
            plain(&asked),
            ["│ ASK  rotate the secret", "│ WHY  it leaked"]
        );
        assert_eq!(color_of(&asked, "ASK"), Some(theme::ERR));
        assert_eq!(truncate_start("/a/b/worktree", 8), "…orktree");
    }

    #[test]
    fn an_owed_prompt_leads_with_its_first_sentence_and_underlines_links() {
        let item = step(
            OwedState::Waiting,
            "Publish the report. Read the brief at https://example.com/brief, then post it.",
        );
        let lines = owed_item_lines(&item, "eng-12-fix", &Times::new(), 120);
        assert_eq!(color_of(&lines, "Publish the report."), Some(theme::FG_MID));
        assert_eq!(color_of(&lines, "Read the brief"), Some(theme::FG_DIM));
        let link = lines
            .iter()
            .flat_map(|line| &line.spans)
            .find(|span| span.content == "https://example.com/brief")
            .expect("the address is a span of its own, without its comma");
        assert_eq!(link.style, link_style());
        // A check's opening line leads; the why after it recedes.
        let check = check(
            VerifyStage::Staging,
            OwedState::Due,
            "Logins survive a deploy\nOnly staging restarts the workers.",
        );
        let lines = owed_item_lines(&check, "eng-12-fix", &Times::new(), 120);
        assert_eq!(color_of(&lines, "Logins survive"), Some(theme::FG));
        assert_eq!(color_of(&lines, "Only staging"), Some(theme::FG_MID));
    }

    #[test]
    fn scroll_is_clamped_to_the_content() {
        let mut model = Model {
            board: Arc::new(Board {
                rows: vec![row()],
                ..Default::default()
            }),
            selected: Some(0),
            details_scroll: 500,
            ..Model::default()
        };
        model.rebuild_items();
        model.selected = Some(0);
        let mut terminal = Terminal::new(TestBackend::new(60, 12)).unwrap();
        terminal
            .draw(|frame| render(frame, &mut model, frame.area()))
            .unwrap();
        assert!(model.details_scroll > 0 && model.details_scroll < 500);
    }

    #[test]
    fn content_starts_below_a_blank_row_and_the_title_is_regular_weight() {
        let mut plain = row();
        plain.work = None;
        for row in [row(), plain] {
            let lines = screen(row, 70, 40);
            assert!(lines[1].trim_matches(|c| c == '│' || c == ' ').is_empty());
            assert!(
                lines[2].contains("Fix the flaky login test"),
                "{}",
                lines[2]
            );
        }
        let title = title_lines("Fix it", None, 40);
        assert!(!title[0].style.add_modifier.contains(Modifier::BOLD));
        assert_eq!(title[0].style.fg, Some(theme::FG_BRIGHT));
    }

    #[test]
    fn landed_rows_name_the_base_they_merged_into() {
        let mut landed = row();
        landed.git.landed_on = Some(crate::LandingKind::Base);
        landed.detail_groups[0] = group("branch", &["feature/eng-12", "origin/main"]);
        let lines = screen(landed, 90, 40);
        assert!(find(&lines, "   git ").contains("merged into origin/main"));
    }

    fn waits(key: &str, text: &str, state: WatchTruth) -> WatchConditionView {
        WatchConditionView {
            key: key.into(),
            text: text.into(),
            state,
            ..Default::default()
        }
    }

    /// Lines as text, with the no-break spaces that hold a mark to its words
    /// written as plain ones.
    fn plain(lines: &[Line<'_>]) -> Vec<String> {
        lines
            .iter()
            .map(|line| line.to_string().replace('\u{a0}', " "))
            .collect()
    }

    use wt_core::{OwedKind, OwedPhase, OwedState, VerifyStage};

    fn check(stage: VerifyStage, state: OwedState, steps: &str) -> OwedView {
        let mut check = OwedView::new(OwedKind::Check, state, steps);
        check.stage = Some(stage);
        check
    }

    fn step(state: OwedState, what: &str) -> OwedView {
        let mut step = OwedView::new(OwedKind::Step, state, what);
        step.by = Some("eng-12-fix".into());
        step
    }

    fn gate(what: &str) -> OwedView {
        OwedView::new(OwedKind::Gate, OwedState::Waiting, what)
    }

    fn landed(phase: OwedPhase, owes: Vec<OwedView>) -> BoardRow {
        let mut row = row();
        row.git.landed_on = Some(crate::LandingKind::Base);
        row.owed_phase = Some(phase);
        row.owes = owes;
        row
    }

    /// The status banner, then what the row owes as the pane lists it
    /// after the facts.
    fn banner(row: &BoardRow, times: &Times, width: usize) -> Vec<Line<'static>> {
        let mut lines = work_status_block(row, width);
        lines.extend(owes_block(row, times, width));
        lines
    }

    #[test]
    fn a_babysat_rows_status_line_wears_the_carriage_in_its_status_colour() {
        let babysat = BoardRow {
            babysat: true,
            ..row()
        };
        let styled = banner(&babysat, &Times::new(), 80);
        let header = plain(&styled)
            .into_iter()
            .find(|line| line.contains("ready"))
            .unwrap();
        assert!(
            header.starts_with(&format!("{} ready", glyphs::BABY)),
            "{header}"
        );
        assert_eq!(
            color_of(&styled, glyphs::BABY),
            Some(badges::work_state_color(WorkState::Ready))
        );
        assert!(
            !block(&row(), 80)
                .iter()
                .any(|line| line.contains(glyphs::BABY))
        );
    }

    #[test]
    fn an_empty_value_starts_where_a_value_after_a_glyph_does() {
        let row = BoardRow {
            issue_id: None,
            dev_status: Some("not running".into()),
            detail_groups: vec![group("issue", &[]), group("dev", &[])],
            ..row()
        };
        let shown = screen(row, 100, 30);
        let column = |needle: &str| {
            let line = shown.iter().find(|line| line.contains(needle)).unwrap();
            line[..line.find(needle).unwrap()].width()
        };
        assert_eq!(column("—"), column("not running"), "{shown:#?}");
    }

    fn block(row: &BoardRow, width: usize) -> Vec<String> {
        plain(&banner(row, &Times::new(), width))
    }

    /// The color of the first span holding `needle`.
    fn color_of(lines: &[Line<'_>], needle: &str) -> Option<ratatui::style::Color> {
        lines
            .iter()
            .flat_map(|line| &line.spans)
            .find(|span| span.content.contains(needle))
            .and_then(|span| span.style.fg)
    }

    /// A row owing one of everything, as the pane's examples show it.
    fn owing_row() -> BoardRow {
        let labelled = |key: &str, text: &str, label: &str, state| WatchConditionView {
            label: label.into(),
            ..waits(key, text, state)
        };
        let mut clears = gate("prod secret missing from the vault the worker reads");
        clears.id = Some("gate22".into());
        clears.conditions = vec![waits(
            "#3806:production",
            "#3806 in production",
            WatchTruth::NotYet,
        )];
        let mut merged = step(
            OwedState::Waiting,
            "Before the release carrying #3879: confirm api-prod's add-on route answers 200 for a brand with the add-on, and 404 without it.",
        );
        merged.before_release = true;
        merged.conditions = vec![labelled("merged", "merged", "merged", WatchTruth::NotYet)];
        let mut soon = labelled("at:1800000000000", "17:00", "17:00", WatchTruth::NotYet);
        soon.at_ms = Some(1_800_000_000_000);
        let mut timed = step(OwedState::Waiting, "Run the smoke test against staging");
        timed.by = Some("manager".into());
        timed.conditions = vec![soon];
        timed.next_at_ms = Some(1_800_000_000_000);
        timed.due_in = Some("2h 10m".into());
        let mut due = step(
            OwedState::Due,
            "confirm prod logs, then open the PR retiring the old path",
        );
        due.id = Some("93co6q".into());
        due.due_at = Some("11:36".into());
        let mut row = row();
        let work = row.work.as_mut().unwrap();
        work.blocked = true;
        work.record.as_mut().unwrap().blocked_on = Some("prod secret missing".into());
        // A host on an older build still sends the path.
        row.detail_groups.insert(1, group("path", &[]));
        // As the host orders them: due, the gate, then what waits.
        row.owes = vec![
            due,
            clears,
            check(
                VerifyStage::Staging,
                OwedState::Waiting,
                "Chat topic sweep and queue run on the Worker crons. STEPS: 1. post three 50+ char messages in one channel of a brand with topics 2. after the next :07/:22/:37/:52, entity_topics rows exist for the brand and the queue table is empty again 3. the Worker log shows one sweep and no retries",
            ),
            check(
                VerifyStage::Production,
                OwedState::Waiting,
                "STEPS: 1. curl the endpoint 2. read the Worker log",
            ),
            merged,
            timed,
        ];
        row.watches = vec![WatchView {
            id: "tell44".into(),
            by: "human".into(),
            conditions: vec![waits("production", "in production", WatchTruth::NotYet)],
            actions: vec![WatchActionKind::Notify],
            ..Default::default()
        }];
        row
    }

    /// `left` with `right` ending at the pane's edge.
    fn edge(left: &str, right: &str, width: usize) -> String {
        format!(
            "{left}{}{right}",
            " ".repeat(width - left.width() - right.width())
        )
    }

    #[test]
    fn what_a_row_owes_is_listed_in_full_in_one_column_after_its_mark() {
        let row = owing_row();
        let bell = glyphs::WATCH;
        let styled = owes_block(&row, &Times::new(), 86);
        let lines = plain(&styled);
        assert_eq!(
            lines,
            [
                // Due first, then staging, production, a known time, other
                // work and the gate; what only tells the person comes last.
                edge("● since 11:36", "wt done 93co6q", 86),
                "  confirm prod logs, then open the PR retiring the old path".to_owned(),
                String::new(),
                edge("○ staging", "3 steps", 86),
                "  Chat topic sweep and queue run on the Worker crons.".to_owned(),
                "  1. post three 50+ char messages in one channel of a brand with topics".to_owned(),
                "  2. after the next :07/:22/:37/:52, entity_topics rows exist for the brand and the"
                    .to_owned(),
                "     queue table is empty again".to_owned(),
                "  3. the Worker log shows one sweep and no retries".to_owned(),
                String::new(),
                edge("○ production", "2 steps", 86),
                "  1. curl the endpoint".to_owned(),
                "  2. read the Worker log".to_owned(),
                String::new(),
                edge("○ 17:00 · by manager", "in 2h 10m", 86),
                "  Run the smoke test against staging".to_owned(),
                String::new(),
                edge("○ merged", "before release", 86),
                "  Before the release carrying #3879: confirm api-prod's add-on route answers 200 for a"
                    .to_owned(),
                "  brand with the add-on, and 404 without it.".to_owned(),
                String::new(),
                "⊘ before merge".to_owned(),
                "  prod secret missing from the vault the worker reads".to_owned(),
                "  clears when ○ #3806 in production".to_owned(),
                String::new(),
                format!("{bell} tells you when ○ in production"),
            ]
        );
        // Due is the mark and the color of the "when", not a word.
        assert_eq!(color_of(&styled[..1], "●"), Some(theme::WARN));
        assert_eq!(color_of(&styled[..1], "since 11:36"), Some(theme::WARN));
        assert_eq!(color_of(&styled[..1], "wt done"), Some(theme::FG_DIM));
        assert_eq!(color_of(&styled[1..2], "confirm"), Some(theme::FG));
        assert_eq!(color_of(&styled[3..4], "○"), Some(theme::FG_DIM));
        assert_eq!(color_of(&styled[3..4], "staging"), Some(theme::FG_MID));
        assert_eq!(color_of(&styled[4..5], "Chat"), Some(theme::FG_MID));
        assert_eq!(color_of(&styled[21..22], "⊘"), Some(theme::WARN));
        assert_eq!(
            color_of(&styled[23..24], "clears when"),
            Some(theme::FG_DIM)
        );
        assert_eq!(color_of(&styled[25..], "tells you"), Some(theme::FG_DIM));
        // Every width keeps the one column and the right edge.
        for width in [196, 116, 86, 56, 30, 20] {
            let lines = plain(&owes_block(&row, &Times::new(), width));
            assert!(lines.iter().all(|line| line.width() <= width), "{lines:#?}");
            for line in lines.iter().filter(|line| !line.is_empty()) {
                let mut chars = line.chars();
                let (mark, gap) = (chars.next(), chars.next());
                assert!(
                    gap == Some(' ') && (mark == Some(' ') || chars.next() != Some(' ')),
                    "{line:?}"
                );
            }
            if width >= 56 {
                assert_eq!(lines[0], edge("● since 11:36", "wt done 93co6q", width));
            }
        }
        // Too narrow to set a detail apart, it follows the "when".
        let narrow = plain(&owes_block(&row, &Times::new(), 20));
        assert_eq!(narrow[..2], ["● since 11:36 · wt", "  done 93co6q"]);
        // Nothing folds and nothing is left for wt owed to list.
        let mut many = owing_row();
        many.owes = (0..12)
            .map(|index| step(OwedState::Waiting, &format!("step {index}")))
            .collect();
        let lines = block(&many, 86);
        assert_eq!(
            lines
                .iter()
                .filter(|line| line.starts_with("  step "))
                .count(),
            12
        );
        let said = lines.join("\n");
        assert!(!said.contains("more (wt owed)") && !said.contains("steps\n  V "));
    }

    #[test]
    fn owed_items_say_who_set_them_and_how_delivery_stands() {
        let labelled = |key: &str, text: &str, label: &str, state| WatchConditionView {
            label: label.into(),
            ..waits(key, text, state)
        };
        let mut sealed = labelled(
            "check:vault=X",
            "check vault=X",
            "check vault",
            WatchTruth::Unknown,
        );
        sealed.reason = Some("exited 2: vault sealed".into());
        let mut unknown = step(OwedState::Waiting, "rotate the key");
        unknown.conditions = vec![sealed];
        let mut both = step(OwedState::Waiting, "retire the flag\nthen report");
        both.before_release = true;
        both.due_in = Some("6d".into());
        both.conditions = vec![
            labelled(
                "#38:staging",
                "#38 on staging",
                "#38 staging",
                WatchTruth::Holds,
            ),
            labelled("merged", "merged", "merged", WatchTruth::NotYet),
        ];
        let mut unsure = step(OwedState::Due, "confirm the dashboard");
        unsure.id = Some("abc234".into());
        unsure.unconfirmed = true;
        let mut awaiting = check(VerifyStage::Staging, OwedState::Waiting, "open /health");
        awaiting.awaiting_deploy = true;
        let mut overdue = check(VerifyStage::Production, OwedState::Due, "open /health");
        overdue.overdue = true;
        let mut clearing = gate("QA sign-off");
        clearing.conditions = vec![waits("merged", "merged", WatchTruth::Holds)];
        clearing.met = true;
        clearing.wakes = true;
        let mut row = row();
        // The pane orders them, whatever order the host sent.
        row.owes = vec![
            gate("QA sign-off"),
            clearing,
            unknown,
            both,
            awaiting,
            unsure,
            overdue,
        ];
        let styled = owes_block(&row, &Times::new(), 100);
        assert_eq!(
            plain(&styled),
            [
                edge("● due · delivery not confirmed", "wt done abc234", 100),
                "  confirm the dashboard".to_owned(),
                String::new(),
                edge("● production", "overdue", 100),
                "  open /health".to_owned(),
                String::new(),
                edge("○ staging", "awaiting deploy", 100),
                "  open /health".to_owned(),
                String::new(),
                edge("? check vault · exited 2: vault sealed", "", 100)
                    .trim_end()
                    .to_owned(),
                "  rotate the key".to_owned(),
                String::new(),
                // A detail of its own leaves "before release" beside the
                // "when"; the author's lines are kept.
                edge("○ #38 staging & merged · before release", "in 6d", 100),
                "  retire the flag".to_owned(),
                "  then report".to_owned(),
                String::new(),
                "⊘ before merge".to_owned(),
                "  QA sign-off".to_owned(),
                "  a person clears it".to_owned(),
                String::new(),
                "⊘ before merge".to_owned(),
                "  QA sign-off".to_owned(),
                "  clears when ✓ merged, then wakes the session · delivering".to_owned(),
            ]
        );
        assert_eq!(color_of(&styled[3..4], "overdue"), Some(theme::ERR));
        assert_eq!(color_of(&styled[3..4], "production"), Some(theme::ERR));
        // A known time orders what is scheduled, soonest first, ahead of
        // other work; the host's own filing wins over the view's.
        let timed = |what: &str, at_ms: u64| {
            let mut item = step(OwedState::Waiting, what);
            item.next_at_ms = Some(at_ms);
            item
        };
        let mut deploy = timed("after the deploy", 5);
        deploy.block = Some(crate::OwedBlock::WaitingProduction);
        row.owes = vec![
            step(OwedState::Waiting, "other"),
            timed("later", 9_000),
            timed("sooner", 2_000),
            deploy,
        ];
        let order: Vec<String> = plain(&owes_block(&row, &Times::new(), 100))
            .into_iter()
            .filter_map(|line| line.strip_prefix("  ").map(str::to_owned))
            .collect();
        assert_eq!(order, ["after the deploy", "sooner", "later", "other"]);
    }

    /// A gate now survives a change of state. `wt status` and `wt fleet`
    /// read such a row as `blocked/working`; the banner must not read as if
    /// nothing held it.
    #[test]
    fn a_gated_row_that_is_still_being_worked_on_reads_blocked() {
        for state in [WorkState::Working, WorkState::Review] {
            let mut gated = row();
            let work = gated.work.as_mut().unwrap();
            work.effective_state = Some(state);
            // The core's gate rule covers ready and todo only.
            work.blocked = false;
            let record = work.record.as_mut().unwrap();
            record.state = state;
            record.blocked_on = Some("mobile release".into());
            let header = block(&gated, 200)[0].clone();
            assert!(
                header.starts_with(&format!("⊘ blocked · {}", state.as_str())),
                "{header}"
            );
            // The same row without a gate reads as its state alone.
            gated
                .work
                .as_mut()
                .unwrap()
                .record
                .as_mut()
                .unwrap()
                .blocked_on = None;
            let header = block(&gated, 200)[0].clone();
            assert!(!header.contains("blocked"), "{header}");
            assert!(header.contains(state.as_str()), "{header}");
        }
        // An agent asking a question is said first, gate or not.
        let mut asking = row();
        let work = asking.work.as_mut().unwrap();
        work.effective_state = Some(WorkState::NeedsHuman);
        work.derived = true;
        work.blocked = false;
        work.record.as_mut().unwrap().state = WorkState::Working;
        work.record.as_mut().unwrap().blocked_on = Some("mobile release".into());
        assert!(block(&asking, 200)[0].contains("needs-human · live"));
    }

    #[test]
    fn the_header_counts_what_is_owed_and_a_landed_row_reads_from_its_phase() {
        // Unlanded: the claim, then a pointer to the list below the facts.
        let lines = block(&owing_row(), 120);
        assert_eq!(
            lines[..2],
            [
                "⊘ blocked · ready · risk low · 2h ago · owes 6",
                "│ Lead sentence."
            ]
        );
        assert_eq!(block(&row(), 200)[0], "● ready · risk low · 2h ago");
        let mut live = row();
        live.work.as_mut().unwrap().derived = true;
        assert!(block(&live, 200)[0].starts_with("● ready · live"));
        // A row with no status at all still lists what it owes.
        let mut bare = row();
        bare.work = None;
        assert!(block(&bare, 200).is_empty());
        bare.owes = vec![step(OwedState::Waiting, "rebase onto main")];
        bare.owes[0].conditions = vec![waits("#12", "#12 merged", WatchTruth::NotYet)];
        assert_eq!(block(&bare, 200), ["○ #12 merged", "  rebase onto main"]);
        // Landed: the phase and the counts. The claim's risk and age were
        // about a merge that has happened.
        let mut due = step(OwedState::Due, "confirm prod logs");
        due.id = Some("93co6q".into());
        let waiting = check(VerifyStage::Production, OwedState::Waiting, "a");
        let mut row = landed(OwedPhase::Due, vec![due, waiting]);
        let styled = banner(&row, &Times::new(), 120);
        assert_eq!(
            plain(&styled)[..2],
            ["● due · 1 waiting", "│ Lead sentence."]
        );
        assert_eq!(styled[0].spans[1].style.fg, Some(theme::WARN));
        // An overdue check turns the header red.
        row.owes.insert(
            0,
            check(VerifyStage::Staging, OwedState::Due, "open /health"),
        );
        row.owes[0].overdue = true;
        let styled = banner(&row, &Times::new(), 120);
        assert_eq!(plain(&styled)[0], "● 2 due · 1 waiting");
        assert_eq!(styled[0].spans[1].style.fg, Some(theme::ERR));
        let done = landed(OwedPhase::Done, Vec::new());
        let styled = banner(&done, &Times::new(), 200);
        assert_eq!(
            plain(&styled),
            [
                "✓ done",
                "│ Lead sentence.",
                "│ OPS     none",
                "│ REVERT  safe"
            ]
        );
        assert_eq!(styled[0].spans[1].style.fg, Some(theme::OK));
        // Waiting: what it waits on, as its row in the Landed block says.
        let timed = step(OwedState::Waiting, "rerun the renewal check");
        for (block, expected) in [
            (
                crate::OwedBlock::WaitingStaging,
                "◷ waiting for staging · 1 owed",
            ),
            (
                crate::OwedBlock::WaitingProduction,
                "◷ waiting for production · 1 owed",
            ),
            (crate::OwedBlock::Scheduled, "◷ scheduled · 1 owed"),
            (
                crate::OwedBlock::WaitingOther,
                "◷ waiting on other work · 1 owed",
            ),
        ] {
            let mut row = landed(OwedPhase::Waiting, vec![timed.clone()]);
            row.owed_block = Some(block);
            let styled = banner(&row, &Times::new(), 200);
            assert_eq!(plain(&styled)[0], expected);
            // Nothing is asked of anyone yet.
            assert_eq!(styled[0].spans[1].style.fg, Some(theme::FG_MID));
        }
        // Someone still at work on a landed row is not hidden by its phase,
        // and a host that does not file its rows still says it waits.
        let mut busy = landed(OwedPhase::Waiting, vec![timed]);
        busy.work.as_mut().unwrap().effective_state = Some(WorkState::Working);
        assert_eq!(block(&busy, 200)[0], "◷ waiting · 1 owed · working");
        // A row that asks for a person leads with the ask, in red, in
        // every phase: a green `done` is not the first thing read.
        let red = badges::LandedNeed::Human.color();
        let mut asks = landed(OwedPhase::Done, Vec::new());
        asks.work.as_mut().unwrap().effective_state = Some(WorkState::NeedsHuman);
        let styled = banner(&asks, &Times::new(), 200);
        assert_eq!(plain(&styled)[0], "● needs-human · ✓ done");
        assert_eq!(styled[0].spans[1].style.fg, Some(red));
        assert_eq!(color_of(&styled, "done"), Some(theme::OK));
        // The rail beside the note is the ask's colour too.
        assert_eq!(color_of(&styled, "│"), Some(red));
        busy.work.as_mut().unwrap().effective_state = Some(WorkState::NeedsHuman);
        busy.work.as_mut().unwrap().derived = true;
        assert_eq!(
            block(&busy, 200)[0],
            "● needs-human · live · ◷ waiting · 1 owed"
        );
    }

    #[test]
    fn a_step_due_since_a_time_reads_the_controllers_clock() {
        let at_ms = 1_800_000_000_000;
        let mut due = step(OwedState::Due, "confirm prod logs");
        due.due_at_ms = Some(at_ms);
        due.due_at = Some("11:36".into());
        let row = landed(OwedPhase::Due, vec![due]);
        assert!(plain(&owes_block(&row, &Times::new(), 80))[0].starts_with("● since 11:36"));
        let times: Times = [(
            at_ms,
            LocalStamp {
                day: "today".into(),
                clock: "12:36".into(),
                terse: "12:36".into(),
            },
        )]
        .into();
        assert!(plain(&owes_block(&row, &times, 80))[0].starts_with("● since 12:36"));
    }

    #[test]
    fn the_pane_reads_the_same_at_every_width_and_scrolls_to_its_end() {
        for width in [200u16, 120, 90] {
            let lines = screen(owing_row(), width, 60);
            let at = |needle: &str| {
                lines
                    .iter()
                    .position(|line| line.contains(needle))
                    .unwrap_or_else(|| panic!("{needle:?} missing from:\n{}", lines.join("\n")))
            };
            // The banner and its note, the facts, one blank line, then all
            // of what is owed and what the person is told.
            let order = [
                at("Fix the flaky login test"),
                at("⊘ blocked · ready · risk low · 2h ago · owes 6"),
                at("REVERT"),
                at(&format!("branch {}  feature/eng-12", glyphs::BRANCH)),
                at("   git "),
                at("● since 11:36"),
                at("○ staging"),
                at("3. the Worker log shows one sweep"),
                at("○ production"),
                at("○ 17:00"),
                at("○ merged"),
                at("⊘ before merge"),
                at("clears when"),
                at("tells you when"),
                at("Won't rebase cleanly"),
            ];
            assert!(order.is_sorted(), "{order:?}\n{}", lines.join("\n"));
            assert_eq!(at("   git ") + 2, at("● since 11:36"));
            let blank = |line: &str| line.trim_matches(|c| c == '│' || c == ' ').is_empty();
            assert!(blank(&lines[at("   git ") + 1]));
            // Right-hand details end one cell inside the border.
            for detail in ["wt done 93co6q", "3 steps", "in 2h 10m", "before release"] {
                let line = find(&lines, detail);
                assert!(
                    line.trim_end_matches('│').ends_with(&format!("{detail} ")),
                    "{line}"
                );
            }
            let said = lines.join("\n");
            assert!(!said.contains("/very/long/path"), "{said}");
            assert!(!said.contains("(agent)") && !said.contains("V shows"));
        }
        // Scrolled as far as it goes, a short pane ends on the last line.
        let mut model = Model {
            board: Arc::new(Board {
                rows: vec![owing_row()],
                ..Default::default()
            }),
            selected: Some(0),
            details_scroll: u16::MAX,
            ..Model::default()
        };
        model.rebuild_items();
        model.selected = Some(0);
        let mut terminal = Terminal::new(TestBackend::new(90, 14)).unwrap();
        terminal
            .draw(|frame| render(frame, &mut model, frame.area()))
            .unwrap();
        let buffer = terminal.backend().buffer();
        let last: String = (0..90).map(|x| buffer[(x, 12)].symbol()).collect();
        assert!(last.contains("+2 unresolved threads"), "{last}");
    }

    #[test]
    fn the_title_sits_one_row_below_the_border_however_it_wraps() {
        let long = "Sweep chat topics on the Worker crons and drain the queue after every run so nothing is left behind";
        let blank = |line: &str| {
            line.trim_matches(|c| c == '│' || c == '┃' || c == ' ')
                .is_empty()
        };
        for (title, source) in [
            ("Fix the flaky login test", TitleSource::Agent),
            (long, TitleSource::Agent),
            (long, TitleSource::User),
        ] {
            // Content that fits, and content that overflows the pane.
            for height in [60, 12] {
                let mut row = owing_row();
                row.title = title.into();
                row.title_source = source;
                let lines = screen(row, 60, height);
                assert!(blank(&lines[1]), "{}", lines.join("\n"));
                assert!(lines[2].contains(&title[..20]), "{}", lines.join("\n"));
                assert!(!lines.join("\n").contains("(agent)"));
            }
        }
        // Only a person's title says whose it is.
        let mut named = row();
        named.title_source = TitleSource::User;
        let lines = screen(named, 70, 40);
        assert!(find(&lines, "Fix the flaky login test").contains("(user)"));
        // A pane too short to spare a row spends them all on content.
        let lines = screen(row(), 70, 5);
        assert!(
            lines[1].contains("Fix the flaky login test"),
            "{}",
            lines[1]
        );
    }

    #[test]
    fn notifications_are_dim_lines_after_the_block_and_six_are_listed() {
        let at_ms = 1_800_000_000_000;
        let mut due = waits("at:1800000000000", "17:00", WatchTruth::NotYet);
        due.at_ms = Some(at_ms);
        due.due_in = Some("2h10m".into());
        let tell = |id: &str, conditions| WatchView {
            id: id.into(),
            by: "human".into(),
            conditions,
            actions: vec![WatchActionKind::Notify],
            ..Default::default()
        };
        let mut row = row();
        row.work = None;
        row.watches = vec![
            tell(
                "tell44",
                vec![waits("merged", "merged", WatchTruth::NotYet)],
            ),
            WatchView {
                by: "manager".into(),
                headline: Some("time to cut the release".into()),
                ..tell("tell55", vec![due])
            },
            // Its wake is in the owed list; it is not said again here.
            WatchView {
                id: "wake33".into(),
                actions: vec![WatchActionKind::Wake],
                ..Default::default()
            },
        ];
        let bell = glyphs::WATCH;
        let styled = notify_lines(&row, &Times::new(), 200);
        assert_eq!(
            plain(&styled),
            [
                format!("{bell} tells you when ○ merged"),
                edge(
                    &format!("{bell} tells you at 17:00 · time to cut the release · by manager"),
                    "in 2h10m",
                    200
                ),
            ]
        );
        assert_eq!(styled[0].spans[0].style.fg, Some(badges::WAITING));
        // Met under paused automations: held, not delivering.
        let mut held = row.clone();
        held.watches.truncate(1);
        held.watches[0].conditions[0].state = WatchTruth::Holds;
        held.watches[0].met = true;
        held.watches[0].held = true;
        assert_eq!(
            plain(&notify_lines(&held, &Times::new(), 200)),
            [format!(
                "{bell} tells you when ✓ merged · held: automations paused"
            )]
        );
        held.watches[0].held = false;
        let styled = notify_lines(&held, &Times::new(), 200);
        assert!(plain(&styled)[0].ends_with("✓ merged · delivering"));
        assert_eq!(styled[0].spans[0].style.fg, Some(theme::OK));
        // Unreadable: the bell warns and the reason follows dimly.
        held.watches[0].met = false;
        held.watches[0].conditions[0].state = WatchTruth::Unknown;
        held.watches[0].conditions[0].reason = Some("no current data".into());
        let styled = notify_lines(&held, &Times::new(), 200);
        assert_eq!(
            plain(&styled),
            [format!("{bell} tells you when ? merged (no current data)")]
        );
        assert_eq!(styled[0].spans[0].style.fg, Some(theme::WARN));
        let mut busy = row.clone();
        busy.watches = (0..8)
            .map(|index| {
                tell(
                    &format!("tell{index}"),
                    vec![waits("merged", "merged", WatchTruth::NotYet)],
                )
            })
            .collect();
        let lines = plain(&notify_lines(&busy, &Times::new(), 200));
        assert_eq!(lines.len(), 7);
        assert_eq!(lines[6], "  +2 more · V shows all");
        // Narrow panes wrap under the words, not under the bell.
        let narrow = notify_lines(&row, &Times::new(), 30);
        assert!(narrow.iter().all(|line| line.width() <= 30), "{narrow:?}");
        let narrow = plain(&narrow);
        let hang = " ".repeat(bell.width() + 1);
        assert!(narrow.len() > 2);
        assert!(
            narrow[2].starts_with(&hang) && !narrow[2][hang.len()..].starts_with(' '),
            "{narrow:?}"
        );
    }

    #[test]
    fn the_pane_orders_header_note_facts_then_what_is_owed() {
        let mut waiting = row();
        waiting.owes = vec![check(
            VerifyStage::Staging,
            OwedState::Waiting,
            "Look. STEPS: 1. open /health",
        )];
        waiting.watches = vec![WatchView {
            id: "tell44".into(),
            by: "human".into(),
            conditions: vec![waits("merged", "merged", WatchTruth::NotYet)],
            actions: vec![WatchActionKind::Notify],
            ..Default::default()
        }];
        let lines = screen(waiting, 70, 40);
        let at = |needle: &str| {
            lines
                .iter()
                .position(|line| line.contains(needle))
                .unwrap_or_else(|| panic!("{needle:?} missing from:\n{}", lines.join("\n")))
        };
        let order = [
            at("● ready · risk low · 2h ago · owes 1"),
            at("REVERT"),
            at("feature/eng-12"),
            at("○ staging"),
            at("1. open /health"),
            at("tells you when"),
        ];
        assert!(order.is_sorted(), "{order:?}\n{}", lines.join("\n"));
        // A row with no saved status still shows what it waits for.
        let mut bare = row();
        bare.work = None;
        bare.watches = vec![WatchView {
            actions: vec![WatchActionKind::Notify],
            conditions: vec![waits("ready", "ready", WatchTruth::NotYet)],
            ..Default::default()
        }];
        let lines = screen(bare, 70, 40);
        assert!(find(&lines, "tells you when").contains("ready"));
    }

    fn section_screen(rows: Vec<BoardRow>, key: &str) -> Vec<String> {
        let count = rows.len();
        let board = Board {
            rows,
            sections: vec![BoardSection {
                key: key.into(),
                title: "To Merge".into(),
                folded: true,
                rows: (0..count).collect(),
            }],
            ..Default::default()
        };
        let mut model = Model {
            board: Arc::new(board),
            ..Model::default()
        };
        model.rebuild_items();
        model.selected = Some(0);
        assert!(
            model.selected_row().is_none(),
            "the folded header is selected"
        );
        let mut terminal = Terminal::new(TestBackend::new(80, 40)).unwrap();
        terminal
            .draw(|frame| render(frame, &mut model, frame.area()))
            .unwrap();
        let buffer = terminal.backend().buffer();
        (0..40)
            .map(|y| (0..80).map(|x| buffer[(x, y)].symbol()).collect::<String>())
            .collect()
    }

    /// The status line breaks only between its items, so no line starts or
    /// ends with a separator, and later lines start under the first one's
    /// text.
    #[test]
    fn the_status_line_wraps_between_items_and_never_starts_with_a_separator() {
        let mut row = owing_row();
        row.work.as_mut().unwrap().stale = Some(true);
        row.work.as_mut().unwrap().record.as_mut().unwrap().extra.insert(
            "stamp".into(),
            serde_json::json!({"skill": "fable-review", "sha": "abc", "at": "2026-10-09T00:00:00Z"}),
        );
        let header = |width| {
            plain(&work_status_block(&row, width))
                .into_iter()
                .take_while(|line| !line.starts_with('│'))
                .collect::<Vec<_>>()
        };
        let whole = header(200);
        assert_eq!(whole.len(), 1);
        assert!(whole[0].contains(" · commits since · owes 6"), "{whole:?}");
        for width in 20..whole[0].width() {
            let lines = header(width);
            assert!(lines.len() > 1, "{width}: {lines:?}");
            for line in &lines {
                assert!(!line.trim_start().starts_with('·'), "{width}: {lines:?}");
                assert!(!line.trim_end().ends_with('·'), "{width}: {lines:?}");
                assert!(line.width() <= width, "{width}: {lines:?}");
            }
            assert!(
                lines[1..].iter().all(|line| line.starts_with("  ")),
                "{width}: {lines:?}"
            );
            let joined = lines
                .iter()
                .map(|line| line.trim())
                .collect::<Vec<_>>()
                .join(" · ");
            assert_eq!(joined, whole[0], "{width}");
        }
    }

    /// The Landed block's pane says what its header counts, then draws its
    /// rows as the block does (prefix, title, what each waits for, glyphs),
    /// grouped by what they need, with how long ago each landed and whether
    /// `c` would remove a done row. No asserted states, risks, attention
    /// count or merge gates.
    #[test]
    fn the_landed_blocks_pane_lists_what_its_header_counts() {
        use crate::OwedBlock;
        let filed = |key: &str, block: OwedBlock, owes: Vec<OwedView>| {
            let phase = match block {
                OwedBlock::Due => OwedPhase::Due,
                OwedBlock::Done => OwedPhase::Done,
                _ => OwedPhase::Waiting,
            };
            let mut row = landed(phase, owes);
            row.key = key.into();
            row.slug = key.into();
            row.title = format!("Title of {key}");
            row.owed_block = Some(block);
            // A clean landed checkout with nothing open: only what the
            // block is about shows beside it.
            row.pr = None;
            row.sessions.clear();
            row.git = crate::GitPresentation {
                head_sha: Some("abc123".into()),
                tracked_changes: Some(0),
                untracked_files: Some(0),
                landed_on: Some(crate::LandingKind::Base),
                landed_at_ms: Some(super::super::text::now_ms() - 3 * 86_400_000),
                base_conflicts: Some(Vec::new()),
                ..Default::default()
            };
            // A gate asserted before the merge is not what the block waits on.
            row.work
                .as_mut()
                .unwrap()
                .record
                .as_mut()
                .unwrap()
                .blocked_on = Some("needs the importer".into());
            row
        };
        let mut headed = check(VerifyStage::Staging, OwedState::Due, "x");
        headed.headline = "Import preview renders".into();
        let mut step_due = step(OwedState::Due, "x");
        step_due.headline = "delete the flag".into();
        step_due.due_at_ms = Some(1_000);
        let mut timed = step(OwedState::Waiting, "x");
        timed.next_at_ms = Some(2_000);
        timed.conditions = vec![WatchConditionView {
            at_ms: Some(2_000),
            ..waits("at", "at 09:00 tomorrow", WatchTruth::NotYet)
        }];
        let mut other = step(OwedState::Waiting, "x");
        other.conditions = vec![WatchConditionView {
            label: "u-work merged".into(),
            ..waits("u-work", "u-work merged", WatchTruth::NotYet)
        }];
        let mut dirty = filed("dirty", OwedBlock::Done, Vec::new());
        dirty.git.tracked_changes = Some(2);
        dirty.number = wt_core::WorktreeId::parse("C7");
        let rows = vec![
            filed("done", OwedBlock::Done, Vec::new()),
            dirty,
            filed(
                "due",
                OwedBlock::Due,
                vec![
                    headed,
                    step_due,
                    check(VerifyStage::Production, OwedState::Waiting, "x"),
                ],
            ),
            filed(
                "prod",
                OwedBlock::WaitingProduction,
                vec![check(VerifyStage::Production, OwedState::Waiting, "x")],
            ),
            filed("sched", OwedBlock::Scheduled, vec![timed]),
            filed("gate", OwedBlock::WaitingOther, vec![other]),
            filed(
                "stg",
                OwedBlock::WaitingStaging,
                vec![check(VerifyStage::Staging, OwedState::Waiting, "x")],
            ),
        ];
        let mut board = Board {
            sections: vec![BoardSection {
                key: crate::LANDED_SECTION.into(),
                title: crate::LANDED_TITLE.into(),
                folded: true,
                rows: (0..rows.len()).collect(),
            }],
            rows,
            ..Default::default()
        };
        for (at_ms, terse) in [(1_000, "19:34"), (2_000, "Fri 09:00")] {
            board.history_times.insert(
                at_ms,
                LocalStamp {
                    terse: terse.into(),
                    ..Default::default()
                },
            );
        }
        let model = Model {
            board: Arc::new(crate::cleanup::sessions_read(board)),
            ..Model::default()
        };
        let lines = plain(&section_lines(
            &model.board.sections[0],
            &model,
            60,
            usize::MAX,
        ));
        let lines: Vec<&str> = lines.iter().map(|line| line.trim_end()).collect();
        let (merge, dot, pencil) = (glyphs::MERGE, glyphs::DOT, glyphs::PENCIL);
        // One line a row, as its row in the block draws it, under what it
        // needs, most urgent first; nothing it owes is spelled out. The
        // done group says what `c` removes, and why it keeps the rest.
        assert_eq!(
            lines,
            [
                format!("{merge} 1 due · {merge} 4 waiting · {merge} 2 done"),
                String::new(),
                "due                                                   landed".to_owned(),
                format!("{merge}   Title of due                      due staging  {dot} 2    3d"),
                "waiting".to_owned(),
                format!("{merge}   Title of stg                          staging         3d"),
                format!("{merge}   Title of prod                      production         3d"),
                format!("{merge}   Title of sched                      Fri 09:00         3d"),
                format!("{merge}   Title of gate                      other work         3d"),
                "done · 1 of 2 safe to remove (c)".to_owned(),
                format!("{merge}   Title of done                            done         3d"),
                format!(
                    "{merge}C7 Title of dirty                           done    {pencil}    3d"
                ),
                "    kept: 2 files changed".to_owned(),
                String::new(),
                "TAB expand · V notes · c cleans up · y yank".to_owned(),
            ]
        );
        // The rows are the block's own: the list draws the same line.
        let section: Vec<&BoardRow> = model.board.rows.iter().collect();
        let listed = super::super::list::landed_row_lines(&model, &section, 55);
        let drawn = plain(&listed);
        assert!(
            lines
                .iter()
                .any(|line| line.starts_with(drawn[0].trim_end()))
        );
        // A short pane gives up the reasons, then the headings, then rows.
        let short = |height| {
            plain(&section_lines(&model.board.sections[0], &model, 60, height))
                .into_iter()
                .map(|line| line.trim_end().to_owned())
                .collect::<Vec<_>>()
        };
        let grouped = short(15);
        assert!(grouped.iter().any(|line| line == "waiting"), "{grouped:#?}");
        assert!(
            !grouped.iter().any(|line| line.contains("kept:")),
            "{grouped:#?}"
        );
        let flat = short(9);
        assert!(!flat.iter().any(|line| line == "waiting"), "{flat:#?}");
        assert!(flat.iter().any(|line| line.starts_with('+')), "{flat:#?}");
        for width in [12, 20, 30] {
            let narrow = section_lines(&model.board.sections[0], &model, width, usize::MAX);
            assert!(narrow.iter().all(|line| line.width() <= width), "{width}");
        }
    }

    /// A side of the git line with no counts is left out, not drawn empty.
    #[test]
    fn the_git_line_omits_a_sync_group_it_has_no_counts_for() {
        let text = |row: &BoardRow| Line::from(git_value(row, 200, 0)).to_string();
        assert!(text(&row()).ends_with("(↑2) [↑3 ↓1]"), "{}", text(&row()));
        let mut local = row();
        local.git.upstream = None;
        assert!(text(&local).ends_with("· [↑3 ↓1]"), "{}", text(&local));
        local.git.base_ahead = None;
        assert!(!text(&local).contains('—'), "{}", text(&local));
        assert!(!text(&local).ends_with("· "), "{}", text(&local));
    }

    #[test]
    fn wrapping_never_splits_adjacent_spans_or_no_break_spaces() {
        let spans = vec![
            Span::raw("3 worktrees"),
            Span::raw(" · "),
            Span::raw("●"),
            Span::raw("\u{a0}\u{a0}12\u{a0}needs-human"),
        ];
        let lines = wrap_spans(spans, 20)
            .iter()
            .map(|line| {
                line.spans
                    .iter()
                    .map(|span| span.content.as_ref())
                    .collect::<String>()
            })
            .collect::<Vec<_>>();
        assert_eq!(
            lines.last().unwrap().trim(),
            "●\u{a0}\u{a0}12\u{a0}needs-human"
        );
    }

    #[test]
    fn folded_section_lists_needs_human_notes_and_ranks_states() {
        let mut asking = row();
        asking.slug = "asking".into();
        asking.title = "Needs a credential".into();
        asking.work = Some(WorkPresentation {
            record: Some(WorkStatusRecord {
                note: Some("Need the staging API key from ops".into()),
                ..WorkStatusRecord::new(WorkState::NeedsHuman, "2026-10-09T00:00:00Z")
            }),
            effective_state: Some(WorkState::NeedsHuman),
            ..Default::default()
        });
        let mut gated = row();
        gated.slug = "gated".into();
        gated
            .work
            .as_mut()
            .unwrap()
            .record
            .as_mut()
            .unwrap()
            .blocked_on = Some("release approval".into());
        let mut working = row();
        working.work.as_mut().unwrap().effective_state = Some(WorkState::Working);
        let lines = section_screen(vec![gated, asking, working], "manual");
        // Collapsed, the facts count what blocks; the notes wait for `V`.
        let text = lines.join("\n").replace('\u{a0}', " ");
        assert!(text.contains("1 blocked on you"), "{text}");
        assert!(text.contains("1 gated"), "{text}");
        assert!(!text.contains("Need the staging API key"), "{text}");
        assert!(lines[0].contains("To Merge · 3"), "{}", lines[0]);
        let rollup = find(&lines, "needs-human");
        let ready = rollup.find("ready").unwrap();
        let human = rollup.find("needs-human").unwrap();
        let working = rollup.find("working").unwrap();
        assert!(ready < human && human < working, "{rollup}");
        find(
            &lines,
            "TAB expand · V notes · y yank · L rename · D delete · J/K move",
        );

        // A block wt derives is named and ordered by wt too.
        let derived = section_screen(vec![row()], crate::LANDED_SECTION);
        assert!(!derived.join("\n").contains("J/K move"));
        find(&derived, "TAB expand · V notes · y yank");
    }
}
