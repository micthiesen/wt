//! `cargo xtask docs-check`: knowledge lives in the code (AGENTS.md), because
//! a document beside it goes stale and agents then trust the wrong one. This
//! refuses every document that is not on the short list below, and every
//! mention of a page in `docs/` that is not there.

use std::{path::Path, process::Command};

use anyhow::{Context, Result, bail};

const DOCUMENT_EXTENSIONS: [&str; 6] = ["md", "mdx", "markdown", "rst", "adoc", "org"];

/// Whether the repository-relative `path` is a document that may exist: one a
/// tool reads by that name, or one that records a decision no code can hold.
fn allowed(path: &str) -> bool {
    match path.split('/').collect::<Vec<_>>()[..] {
        ["README.md"]
        | [.., "AGENTS.md"]
        | ["docs", "philosophy.md" | "fleet.md"]
        | [".agents", "skills", _, "SKILL.md"]
        // Embedded in the binary and installed by `wt skills sync`.
        | ["skills", _, "SKILL.md"]
        | ["skills", "instructions.md" | "protocol.md"]
        // Inputs of the skill evals, not text about them.
        | ["evals", "skills", "controls" | "fixtures", ..] => true,
        _ => false,
    }
}

fn is_document(path: &str) -> bool {
    Path::new(path)
        .extension()
        .and_then(|extension| extension.to_str())
        .is_some_and(|extension| {
            DOCUMENT_EXTENSIONS
                .iter()
                .any(|known| extension.eq_ignore_ascii_case(known))
        })
}

/// The `docs/<page>.md` paths `text` names.
fn pages_named(text: &str) -> Vec<&str> {
    text.match_indices("docs/")
        .filter_map(|(start, _)| {
            let rest = &text[start..];
            let end = rest
                .find(|c: char| !(c.is_ascii_alphanumeric() || "/_-.".contains(c)))
                .unwrap_or(rest.len());
            let path = rest[..end].trim_end_matches('.');
            path.ends_with(".md").then_some(path)
        })
        .collect()
}

pub fn check(root: &Path) -> Result<()> {
    // Untracked files count: a new document is refused before it is committed.
    let output = Command::new("git")
        .args([
            "ls-files",
            "-z",
            "--cached",
            "--others",
            "--exclude-standard",
        ])
        .current_dir(root)
        .output()
        .context("listing files for docs-check")?;
    if !output.status.success() {
        bail!(
            "docs-check: git ls-files failed: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }
    let listed = String::from_utf8(output.stdout).context("a file name is not UTF-8")?;
    let mut documents = Vec::new();
    let mut missing = Vec::new();
    for path in listed.split_terminator('\0') {
        // The index still lists a file deleted but not staged; binary files
        // are not UTF-8.
        let Ok(text) = std::fs::read_to_string(root.join(path)) else {
            continue;
        };
        if is_document(path) && !allowed(path) {
            documents.push(path.to_owned());
        }
        for page in pages_named(&text) {
            if !root.join(page).exists() {
                missing.push(format!("{path}: {page}"));
            }
        }
    }
    if !documents.is_empty() {
        bail!(
            "docs-check: documents are not kept in this repository (AGENTS.md, \"Knowledge lives in the code\"). \
             Put what the code cannot show in a comment beside it, and a procedure in a skill:\n  {}",
            documents.join("\n  ")
        );
    }
    if !missing.is_empty() {
        bail!(
            "docs-check: these name a page that does not exist; state the fact or name the item that holds it:\n  {}",
            missing.join("\n  ")
        );
    }
    println!("docs-check: no stray documents");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_listed_documents_may_exist() {
        for path in [
            "README.md",
            "AGENTS.md",
            "crates/AGENTS.md",
            "docs/philosophy.md",
            "docs/fleet.md",
            ".agents/skills/perf/SKILL.md",
            "skills/wt/SKILL.md",
            "skills/protocol.md",
            "evals/skills/fixtures/greeter/README.md",
        ] {
            assert!(is_document(path) && allowed(path), "{path}");
        }
        for path in [
            "docs/other.markdown",
            "crates/wt-core/README.md",
            "NOTES.MD",
            ".agents/skills/perf/notes.md",
            "skills/wt/reference.md",
            "evals/skills/README.md",
            "plan.rst",
        ] {
            assert!(is_document(path) && !allowed(path), "{path}");
        }
        assert!(!is_document("releases.toml"));
    }

    #[test]
    fn a_named_page_is_found_inside_prose() {
        let text = "See docs/fleet.md. Not docs/logo.png, but (docs/philosophy.md#part) too.";
        assert_eq!(pages_named(text), ["docs/fleet.md", "docs/philosophy.md"]);
    }
}
