//! wt's release notes: one entry per release, newest first, in the
//! repository's `releases.toml`. `cargo xtask release` writes each entry into
//! the release commit, the GitHub release body is rendered from it, and the
//! `wt` binary compiles the file in so the board's "What's new" works
//! offline. Entries are short on purpose: the board shows them as they are.

use std::{fmt, sync::OnceLock};

use serde::{Deserialize, Deserializer};

/// The longest title, in characters.
pub const TITLE_MAX: usize = 72;
/// The longest highlight, in characters.
pub const HIGHLIGHT_MAX: usize = 80;
/// The most highlights one release carries.
pub const HIGHLIGHTS_MAX: usize = 4;

/// A release version, `X.Y.Z`.
#[derive(Clone, Copy, Debug, Default, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub struct Version(pub u64, pub u64, pub u64);

impl Version {
    /// `X.Y.Z`, with or without a leading `v`. Anything else (a
    /// prerelease suffix, a development build's `0.0.0-dev`) is `None`.
    pub fn parse(text: &str) -> Option<Self> {
        let text = text.strip_prefix('v').unwrap_or(text);
        let mut parts = text.split('.').map(|part| {
            (!part.is_empty() && part.bytes().all(|byte| byte.is_ascii_digit()))
                .then(|| part.parse().ok())
                .flatten()
        });
        let version = Self(parts.next()??, parts.next()??, parts.next()??);
        parts.next().is_none().then_some(version)
    }
}

impl fmt::Display for Version {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "{}.{}.{}", self.0, self.1, self.2)
    }
}

impl<'de> Deserialize<'de> for Version {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let text = String::deserialize(deserializer)?;
        Self::parse(&text)
            .ok_or_else(|| serde::de::Error::custom(format!("{text:?} is not a X.Y.Z version")))
    }
}

/// One release's notes.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct Release {
    pub version: Version,
    /// `YYYY-MM-DD`, the day it was cut.
    pub date: String,
    /// What the release is about, in one line.
    pub title: String,
    /// What a person notices, one line each. Releases from before the notes
    /// existed have none.
    #[serde(default)]
    pub highlights: Vec<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct File {
    #[serde(default)]
    release: Vec<Release>,
}

/// Every entry of a notes file, newest first, or every problem with it.
pub fn parse(text: &str) -> Result<Vec<Release>, String> {
    let file: File = toml::from_str(text).map_err(|error| error.to_string())?;
    let mut problems = Vec::new();
    for (index, release) in file.release.iter().enumerate() {
        problems.extend(
            problems_with(release)
                .into_iter()
                .map(|problem| format!("v{}: {problem}", release.version)),
        );
        if let Some(newer) = index.checked_sub(1).map(|newer| &file.release[newer])
            && newer.version <= release.version
        {
            problems.push(format!(
                "v{} follows v{}: entries go newest first, one per version",
                release.version, newer.version
            ));
        }
    }
    if problems.is_empty() {
        Ok(file.release)
    } else {
        Err(problems.join("\n"))
    }
}

/// What is wrong with an entry already in the file. Old entries may carry
/// no highlights; a new one must ([`problems_with_new`]).
pub fn problems_with(release: &Release) -> Vec<String> {
    let mut problems = Vec::new();
    if !is_date(&release.date) {
        problems.push(format!("date {:?} is not YYYY-MM-DD", release.date));
    }
    problems.extend(line_problem("title", &release.title, TITLE_MAX));
    if release.highlights.len() > HIGHLIGHTS_MAX {
        problems.push(format!(
            "{} highlights; at most {HIGHLIGHTS_MAX}",
            release.highlights.len()
        ));
    }
    for highlight in &release.highlights {
        problems.extend(line_problem("highlight", highlight, HIGHLIGHT_MAX));
    }
    problems
}

/// What is wrong with an entry a release is about to add.
pub fn problems_with_new(release: &Release) -> Vec<String> {
    let mut problems = problems_with(release);
    if release.highlights.is_empty() {
        problems.push("no highlights; give 1 to 4".to_owned());
    }
    problems
}

/// Titles and highlights are drawn as they are, one line each, and pasted
/// into the GitHub release, so they carry no markup that would show as
/// syntax in one place or the other.
fn line_problem(what: &str, text: &str, max: usize) -> Option<String> {
    let length = text.chars().count();
    if text.trim().is_empty() {
        Some(format!("{what} is empty"))
    } else if text.trim() != text {
        Some(format!("{what} {text:?} has spaces at an end"))
    } else if text.chars().any(char::is_control) {
        Some(format!("{what} {text:?} is not one line"))
    } else if length > max {
        Some(format!(
            "{what} {text:?} is {length} characters; at most {max}"
        ))
    } else if text.contains('\u{2014}') {
        Some(format!("{what} {text:?} has an em dash"))
    } else if ["- ", "* ", "+ ", "# ", "> "]
        .iter()
        .any(|marker| text.starts_with(marker))
    {
        Some(format!("{what} {text:?} starts with Markdown syntax"))
    } else {
        None
    }
}

fn is_date(text: &str) -> bool {
    let bytes = text.as_bytes();
    bytes.len() == 10
        && bytes.iter().enumerate().all(|(index, byte)| match index {
            4 | 7 => *byte == b'-',
            _ => byte.is_ascii_digit(),
        })
}

/// The releases after `from` up to and including `to`, newest first.
pub fn between(releases: &[Release], from: Version, to: Version) -> impl Iterator<Item = &Release> {
    releases
        .iter()
        .filter(move |release| from < release.version && release.version <= to)
}

static TEXT: OnceLock<&'static str> = OnceLock::new();
static PARSED: OnceLock<Vec<Release>> = OnceLock::new();

/// Give the process the notes it was built with. The binary calls this
/// once, first thing; a process that never does has no notes.
pub fn install(text: &'static str) {
    let _ = TEXT.set(text);
}

/// The notes this build carries, newest first, read on first use. The
/// file's own test proves it parses, so a build whose file did not would
/// show no notes rather than fail.
pub fn all() -> &'static [Release] {
    PARSED.get_or_init(|| {
        TEXT.get()
            .and_then(|text| parse(text).ok())
            .unwrap_or_default()
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const FILE: &str = include_str!("../../../releases.toml");

    fn release(version: &str, highlights: &[&str]) -> Release {
        Release {
            version: Version::parse(version).unwrap(),
            date: "2026-12-12".into(),
            title: "A title".into(),
            highlights: highlights.iter().map(|text| (*text).to_owned()).collect(),
        }
    }

    #[test]
    fn the_checked_in_notes_parse_and_obey_the_limits() {
        let releases = parse(FILE).unwrap_or_else(|problems| panic!("releases.toml:\n{problems}"));
        assert!(releases.len() >= 40, "{} entries", releases.len());
        assert!(
            releases
                .iter()
                .take(10)
                .all(|release| !release.highlights.is_empty()),
            "the newest releases carry highlights"
        );
    }

    #[test]
    fn versions_parse_with_or_without_a_v_and_order_numerically() {
        assert_eq!(Version::parse("v0.2.10"), Some(Version(0, 2, 10)));
        assert_eq!(Version::parse("1.0.0"), Some(Version(1, 0, 0)));
        assert!(Version(0, 2, 10) > Version(0, 2, 9));
        for bad in ["", "0.2", "0.2.3.4", "0.2.x", "0.0.0-dev", "0..1", "v"] {
            assert_eq!(Version::parse(bad), None, "{bad}");
        }
        assert_eq!(Version(0, 2, 38).to_string(), "0.2.38");
    }

    #[test]
    fn entries_go_newest_first_once_each() {
        let file = |versions: &[&str]| {
            versions
                .iter()
                .map(|version| {
                    format!("[[release]]\nversion = \"{version}\"\ndate = \"2026-12-12\"\ntitle = \"A title\"\n")
                })
                .collect::<String>()
        };
        assert_eq!(parse(&file(&["0.2.10", "0.2.9"])).unwrap().len(), 2);
        assert!(
            parse(&file(&["0.2.9", "0.2.10"]))
                .unwrap_err()
                .contains("newest first")
        );
        assert!(
            parse(&file(&["0.2.9", "0.2.9"]))
                .unwrap_err()
                .contains("newest first")
        );
        assert!(parse("[[release]]\nversion = \"0.2\"\n").is_err());
        assert!(parse(&format!("{}extra = 1\n", file(&["0.2.9"]))).is_err());
        assert_eq!(parse("").unwrap(), []);
    }

    #[test]
    fn each_limit_is_named() {
        let long = "x".repeat(HIGHLIGHT_MAX + 1);
        let cases: &[(Release, &str)] = &[
            (release("0.2.9", &[]), "no highlights"),
            (release("0.2.9", &["a", "b", "c", "d", "e"]), "at most 4"),
            (release("0.2.9", &[&long]), "81 characters"),
            (release("0.2.9", &["two\nlines"]), "not one line"),
            (release("0.2.9", &["- a bullet"]), "Markdown"),
            (release("0.2.9", &["this \u{2014} that"]), "em dash"),
            (release("0.2.9", &[" padded"]), "spaces"),
        ];
        for (release, expected) in cases {
            let problems = problems_with_new(release).join("; ");
            assert!(
                problems.contains(expected),
                "{problems:?} lacks {expected:?}"
            );
        }
        let mut titled = release("0.2.9", &["fine"]);
        titled.title = "t".repeat(TITLE_MAX + 1);
        assert!(problems_with_new(&titled)[0].contains("title"));
        titled.title = "A title".into();
        titled.date = "12/12/2026".into();
        assert!(problems_with_new(&titled)[0].contains("YYYY-MM-DD"));
        assert_eq!(
            problems_with_new(&release("0.2.9", &["fine"])),
            Vec::<String>::new()
        );
        assert_eq!(problems_with(&release("0.1.9", &[])), Vec::<String>::new());
    }

    #[test]
    fn between_is_after_the_first_and_up_to_the_second() {
        let releases = [
            release("0.2.12", &[]),
            release("0.2.11", &[]),
            release("0.2.10", &[]),
            release("0.2.9", &[]),
        ];
        let versions: Vec<String> = between(&releases, Version(0, 2, 9), Version(0, 2, 11))
            .map(|release| release.version.to_string())
            .collect();
        assert_eq!(versions, ["0.2.11", "0.2.10"]);
    }
}
