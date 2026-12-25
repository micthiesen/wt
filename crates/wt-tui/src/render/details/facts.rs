//! The worktree pane: its title and the definition rows (branch, issue,
//! PR, guide, dev server, sessions, git), and how they compose.

use super::*;

pub(super) fn row_lines(row: &BoardRow, model: &Model, width: usize) -> Vec<Line<'static>> {
    let policy = &model.board.display;
    let now = now_ms();
    // Nearly every title is an agent's; only a person's is worth marking.
    let source = (row.title_source == crate::TitleSource::User).then_some("user");
    let mut lines = title_lines(&row.title, source, width);
    let set_aside = match row.later {
        _ if row.back_today => Some("Back today, after being set aside".to_owned()),
        Some(aside) => Some(match aside.until() {
            Some(day) => format!("Set aside until {} (w brings it back now)", day.label()),
            None => "Set aside until you bring it back (w)".to_owned(),
        }),
        None => None,
    };
    lines.extend(set_aside.into_iter().flat_map(|text| {
        wrap(&text, width)
            .into_iter()
            .map(|line| Line::styled(line, theme::fg(theme::INFO)))
    }));
    let times = &model.board.history_times;
    let work = work_status_block(row, width);
    // A blank row sets the facts apart from what heads the pane, whether
    // or not a status block sits under the title.
    lines.extend(work);
    lines.push(Line::default());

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
    let owes = owes_block(row, times, width);
    if !owes.is_empty() {
        if lines.last().is_some_and(|line| line.width() > 0) {
            lines.push(Line::default());
        }
        lines.extend(owes);
    }

    if !row.notes.is_empty() {
        if lines.last().is_some_and(|line| line.width() > 0) {
            lines.push(Line::default());
        }
        let count = row.notes.len();
        let notes = format!(
            "{} {count} note{} for the agent's next prompt (F)",
            glyphs::NOTE,
            if count == 1 { " waits" } else { "s wait" },
        );
        lines.extend(
            wrap(&notes, width)
                .into_iter()
                .map(|line| Line::styled(line, theme::fg(theme::INFO))),
        );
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

    let pairs = pair_conflicts_block(row, width);
    if !pairs.is_empty() {
        lines.push(Line::default());
        lines.extend(pairs);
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
pub(super) fn title_lines(title: &str, source: Option<&str>, width: usize) -> Vec<Line<'static>> {
    let text = if title.trim().is_empty() {
        "(untitled)"
    } else {
        title
    };
    let mut wrapped = wrap(text, width);
    // Regular weight: the border already names the slug,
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

pub(super) fn label_span(label: &str, label_width: usize) -> Span<'static> {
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
        "follows" => group
            .lines
            .iter()
            .map(|line| glyph_text(glyphs::PLUG, line, theme::FG))
            .collect(),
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
pub(super) fn row_base(row: &BoardRow) -> Option<&str> {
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
pub(super) fn guide_link(buf: &ratatui::buffer::Buffer, area: Rect) -> Option<Rect> {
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
/// Claude Code sessions start without permission prompts, which
/// their lines (or the line saying how to start one) say.
pub(super) fn session_values(
    row: &BoardRow,
    policy: &DisplayPolicy,
    full_permissions: bool,
) -> Vec<Spans> {
    let full = |harness: &str, mut spans: Spans| {
        if full_permissions && harness.eq_ignore_ascii_case("claude") {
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
        // Claude Code compacts at its auto-compact window, well short of a
        // 1M model's window: say which one the share is of.
        let of = session
            .context_window
            .map(|window| format!(" of {}K", window / 1000))
            .unwrap_or_default();
        spans.push(Span::styled(
            format!(" · {percent}%{of} context"),
            theme::dim(),
        ));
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
///
/// Counts are body text, not status hues: yellow and red already mean
/// needs-testing and needs-human, and the verb beside them carries the state.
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
        let mut counts = Vec::new();
        for (sign, n) in [("+", diff.added), ("−", diff.removed)] {
            if n == 0 {
                continue;
            }
            if !counts.is_empty() {
                counts.push(Span::raw(" "));
            }
            counts.push(count(format!("{sign}{n}")));
        }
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
    // With nothing ahead of its base, the last commit is the base's.
    let own_commits = row.git.base_ahead != Some(0);
    if inspectable
        && own_commits
        && let Some(at) = row.git.last_commit_ms
    {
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

/// `(↑a ↓b)`: a zero side is left out, and a group with neither is dim.
fn sync_group(open: &str, close: &str, (ahead, behind): (u32, u32)) -> Spans {
    if ahead == 0 && behind == 0 {
        return vec![Span::styled(format!("{open}↑0 ↓0{close}"), theme::dim())];
    }
    let mut spans = vec![Span::styled(open.to_owned(), theme::dim())];
    if ahead > 0 {
        spans.push(count(format!("↑{ahead}")));
    }
    if ahead > 0 && behind > 0 {
        spans.push(Span::raw(" "));
    }
    if behind > 0 {
        spans.push(count(format!("↓{behind}")));
    }
    spans.push(Span::styled(close.to_owned(), theme::dim()));
    spans
}

fn count(text: String) -> Span<'static> {
    Span::styled(text, theme::fg(theme::FG))
}

#[cfg(test)]
#[path = "facts_tests.rs"]
mod tests;
