use super::*;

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
