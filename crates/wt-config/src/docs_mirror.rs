//! docs/configuration.md mirrors the keys the loader reads (AGENTS.md). The
//! keys come from the serde types each section deserializes into, so a field
//! added, renamed or removed without its documentation fails here.

use super::*;
use known_keys::{keys, sections};

fn code_keys() -> BTreeSet<String> {
    sections()
        .into_iter()
        .flat_map(|(section, _, keys)| keys.into_iter().map(move |key| format!("{section}.{key}")))
        .collect()
}

/// The table above has to name every section the loader reads: each name
/// load.rs passes to `section`, `optional_section` or `raw.get`.
#[test]
fn docs_mirror_section_table_matches_the_loader() {
    let source = std::fs::read_to_string(concat!(env!("CARGO_MANIFEST_DIR"), "/src/load.rs"))
        .expect("read load.rs");
    let read = regex::Regex::new(
        r#"(?:\bsection|optional_section::<[\w:]+>)\(&raw, "(\w+)"|\braw\.get\("(\w+)"\)"#,
    )
    .expect("literal regex");
    let loaded: BTreeSet<&str> = read
        .captures_iter(&source)
        .filter_map(|found| found.get(1).or_else(|| found.get(2)))
        .map(|name| name.as_str())
        .collect();
    let listed: BTreeSet<&str> = sections()
        .iter()
        .map(|(section, _, _)| section.split('.').next().unwrap_or(section))
        .collect();
    assert_eq!(
        loaded, listed,
        "the sections load.rs reads differ from this test's table"
    );
}

#[test]
fn docs_mirror_every_key_is_in_configuration_md() {
    let doc = std::fs::read_to_string(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../docs/configuration.md"
    ))
    .expect("read docs/configuration.md");
    let documented = doc_keys(&doc);
    let code = code_keys();
    // A row may document a whole table: `resources` covers its keys.
    let covers = |row: &str, key: &str| {
        key == row
            || key
                .strip_prefix(row)
                .is_some_and(|rest| rest.starts_with('.'))
    };
    let missing: Vec<&String> = code
        .iter()
        .filter(|key| !documented.iter().any(|row| covers(row, key)))
        .collect();
    let stale: Vec<&String> = documented
        .iter()
        .filter(|row| !code.iter().any(|key| covers(row, key)))
        .collect();
    assert!(
        missing.is_empty() && stale.is_empty(),
        "docs/configuration.md and the loader disagree.\nRead by the loader, no table row in configuration.md: {missing:#?}\nA table row in configuration.md, not read by the loader: {stale:#?}"
    );
}

/// `section.key` for the first cell of each table row under a heading that
/// names a section (`## \`[branch]\``, `## \`[[checks]]\``). Deeper headings
/// without a section name stay in their section.
fn doc_keys(doc: &str) -> BTreeSet<String> {
    let mut keys = BTreeSet::new();
    let mut current: Vec<String> = Vec::new();
    let mut fenced = false;
    for line in doc.lines() {
        if line.starts_with("```") {
            fenced = !fenced;
            continue;
        }
        if fenced {
            continue;
        }
        if line.starts_with('#') {
            let named: Vec<String> = spans(line)
                .filter_map(|span| {
                    span.trim_start_matches('[')
                        .strip_suffix(']')
                        .map(|name| name.trim_end_matches(']').to_owned())
                })
                .collect();
            if !named.is_empty() {
                current = named;
            } else if line.starts_with("## ") || line.starts_with("# ") {
                current.clear();
            }
            continue;
        }
        let Some(cell) = line.strip_prefix('|').and_then(|row| row.split('|').next()) else {
            continue;
        };
        for key in spans(cell) {
            for section in &current {
                keys.insert(format!("{section}.{key}"));
            }
        }
    }
    keys
}

fn spans(line: &str) -> impl Iterator<Item = &str> {
    line.split('`').skip(1).step_by(2)
}

#[test]
fn probe_reads_nested_tables_and_stops_at_values() {
    let github = keys::<GithubConfig>();
    assert!(github.contains("events.port"), "{github:?}");
    assert!(github.contains("reviewers"), "{github:?}");
    assert!(!github.contains("events"), "{github:?}");
}
