//! The doc comments on the types a configuration is read into are its
//! reference, so each key needs one. A lint cannot ask for them: these types
//! sit among others that need none, and a new section would have to opt in.

use super::*;
use known_keys::{keys, sections};

/// The table in known_keys.rs has to name every section the loader reads: each name
/// load.rs passes to `section`, `optional_section` or `raw.get`.
#[test]
fn section_table_matches_the_loader() {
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
        "the sections load.rs reads differ from the table in known_keys.rs"
    );
}

/// Every type in the known_keys.rs table, and every type of theirs, has a doc
/// comment on itself and on each field. A value such as `git` may explain
/// itself; a trigger does not.
#[test]
fn every_configuration_key_has_a_doc_comment() {
    let table = regex::Regex::new(r"keys::<(\w+)>\(\)").expect("literal regex");
    let mut pending: Vec<&str> = table
        .captures_iter(include_str!("known_keys.rs"))
        .filter_map(|found| found.get(1))
        .map(|name| name.as_str())
        .collect();
    assert!(!pending.is_empty(), "no section types in known_keys.rs");
    for name in &pending {
        assert!(definition(name).is_some(), "{name} is not in {SOURCES:?}");
    }
    // `RawAutomation` holds these two as text and a bare table.
    pending.extend(["AutomationTrigger", "McpFollow"]);
    let mut seen = BTreeSet::new();
    let mut undocumented = Vec::new();
    while let Some(name) = pending.pop() {
        let Some((documented, body)) = definition(name).filter(|_| seen.insert(name)) else {
            continue;
        };
        if !documented {
            undocumented.push(name.to_owned());
        }
        let mut documented = false;
        for line in body.map(str::trim) {
            if line.starts_with("///") {
                documented = true;
            } else if !line.is_empty() && !line.starts_with("#[") && !line.starts_with("//") {
                let line = line.trim_start_matches("pub ");
                let (member, kind) = line.split_once(':').unwrap_or((line, ""));
                let needed = !kind.is_empty() || name == "AutomationTrigger";
                if !std::mem::take(&mut documented) && needed {
                    undocumented.push(format!("{name}.{}", member.trim_end_matches(',')));
                }
                pending.extend(kind.split(|c: char| !c.is_alphanumeric() && c != '_'));
            }
        }
    }
    assert!(
        undocumented.is_empty(),
        "add a doc comment saying what each does, its default and its unit: {undocumented:#?}"
    );
}

const SOURCES: [&str; 2] = ["schema.rs", "load.rs"];

/// Whether the struct or enum `name` has a doc comment, and the lines of its
/// body. `None` for a type of another crate.
fn definition(name: &str) -> Option<(bool, impl Iterator<Item = &'static str>)> {
    [include_str!("schema.rs"), include_str!("load.rs")]
        .into_iter()
        .find_map(|source| {
            let lines: Vec<&str> = source.lines().collect();
            let at = lines.iter().position(|line| {
                let line = line.trim_start_matches("pub ");
                line == format!("struct {name} {{") || line == format!("enum {name} {{")
            })?;
            let documented = lines[..at]
                .iter()
                .rev()
                .take_while(|line| line.starts_with("///") || line.starts_with("#["))
                .any(|line| line.starts_with("///"));
            let body: Vec<&str> = lines[at + 1..]
                .iter()
                .take_while(|line| **line != "}")
                .copied()
                .collect();
            Some((documented, body.into_iter()))
        })
}

#[test]
fn probe_reads_nested_tables_and_stops_at_values() {
    let github = keys::<GithubConfig>();
    assert!(github.contains("events.port"), "{github:?}");
    assert!(github.contains("reviewers"), "{github:?}");
    assert!(!github.contains("events"), "{github:?}");
}
