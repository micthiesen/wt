//! A worktree's short number: an alias of its slug that people and agents
//! can say and type. The slug stays the stored identity everywhere.

/// The highest number; allocation wraps back to 1 after it.
pub const WORKTREE_NUMBER_MAX: u16 = 999;

/// How a worktree's number is written in text: `WT-204`.
pub fn worktree_number_label(number: u16) -> String {
    format!("WT-{number}")
}

/// How a person reads a worktree's name where there is room: `WT-204
/// eng-12-fix`, or the slug alone when it has no number.
pub fn worktree_display_name(number: Option<u16>, slug: &str) -> String {
    match number {
        Some(number) => format!("{} {slug}", worktree_number_label(number)),
        None => slug.to_owned(),
    }
}

/// The number `input` names when it is written as one: `204`, `wt-204` or
/// `WT-204` (any case, leading zeros allowed). Anything else is not a number,
/// whatever worktree it might name.
pub fn parse_worktree_number(input: &str) -> Option<u16> {
    let digits = match input.get(..3) {
        Some(prefix) if prefix.eq_ignore_ascii_case("wt-") => &input[3..],
        _ => input,
    };
    if digits.is_empty() || digits.len() > 3 || !digits.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    let number: u16 = digits.parse().ok()?;
    (1..=WORKTREE_NUMBER_MAX)
        .contains(&number)
        .then_some(number)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_written_forms_of_a_number_parse_and_nothing_else_does() {
        for (input, number) in [
            ("204", 204),
            ("wt-204", 204),
            ("WT-204", 204),
            ("Wt-7", 7),
            ("007", 7),
            ("999", 999),
        ] {
            assert_eq!(parse_worktree_number(input), Some(number), "{input}");
        }
        for input in [
            "", "0", "000", "1000", "wt-", "wt-0", "WT-1000", "204a", "eng-204", "wt204", "-204",
            "wt-+1", " 204",
        ] {
            assert_eq!(parse_worktree_number(input), None, "{input}");
        }
        assert_eq!(worktree_number_label(204), "WT-204");
    }
}
