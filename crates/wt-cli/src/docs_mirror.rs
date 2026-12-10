//! docs/cli.md mirrors the Clap command tree (AGENTS.md). These tests derive
//! the commands and flags from `Cli::command()`, so a command added, renamed
//! or removed without its documentation fails here.

use clap::CommandFactory;

use super::Cli;

const DOC: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../../docs/cli.md");

struct Section {
    level: usize,
    heading: String,
    /// The heading and everything under it up to the next heading of the
    /// same or a higher level, code blocks included.
    text: String,
    /// Backticked spans outside code blocks, each with the text before it.
    spans: Vec<(String, String)>,
    /// Backticked spans in the heading and in the first cell of table rows.
    names: Vec<String>,
}

fn sections(doc: &str) -> Vec<Section> {
    let lines: Vec<&str> = doc.lines().collect();
    let mut fenced = false;
    let mut headings = Vec::new();
    for (index, line) in lines.iter().enumerate() {
        if line.starts_with("```") {
            fenced = !fenced;
        } else if !fenced && line.starts_with('#') {
            headings.push((index, line.chars().take_while(|c| *c == '#').count()));
        }
    }
    headings
        .iter()
        .map(|&(start, level)| {
            let end = headings
                .iter()
                .find(|&&(index, other)| index > start && other <= level)
                .map_or(lines.len(), |&(index, _)| index);
            let body = &lines[start..end];
            let mut fenced = false;
            let mut prose = String::new();
            let mut names = spans_of(lines[start]);
            for line in body {
                if line.starts_with("```") {
                    fenced = !fenced;
                } else if !fenced {
                    prose.push_str(line);
                    prose.push('\n');
                    if let Some(cell) = line.strip_prefix('|').and_then(|row| row.split('|').next())
                    {
                        names.extend(spans_of(cell));
                    }
                }
            }
            // Spans can wrap across lines, so they are read from the whole text.
            let parts: Vec<&str> = prose.split('`').collect();
            let spans = parts
                .chunks(2)
                .filter_map(|pair| match pair {
                    [before, span] => Some((before.to_string(), span.replace('\n', " "))),
                    _ => None,
                })
                .collect();
            Section {
                level,
                heading: lines[start].to_owned(),
                text: body.join("\n"),
                spans,
                names,
            }
        })
        .collect()
}

fn spans_of(line: &str) -> Vec<String> {
    line.split('`')
        .skip(1)
        .step_by(2)
        .map(str::to_owned)
        .collect()
}

/// The words of a span, so `wt dev <start|stop>` names `start` and `stop`.
fn words(span: &str) -> impl Iterator<Item = &str> {
    span.split(|c: char| c.is_whitespace() || "|<>[]/".contains(c))
        .filter(|word| !word.is_empty())
}

/// Sections whose heading names `wt <top>`, with what they contain.
fn scope<'a>(sections: &'a [Section], top: &str) -> Vec<&'a Section> {
    let named = format!("wt {top}");
    sections
        .iter()
        .filter(|section| {
            section.level <= 4
                && spans_of(&section.heading).iter().any(|span| {
                    span.strip_prefix(&named)
                        .is_some_and(|rest| rest.is_empty() || rest.starts_with(' '))
                })
        })
        .collect()
}

fn mentions_flag(text: &str, flag: &str) -> bool {
    text.match_indices(flag).any(|(at, _)| {
        let before = text[..at].chars().next_back();
        let after = text[at + flag.len()..].chars().next();
        !before.is_some_and(|c| c.is_ascii_alphanumeric() || c == '-')
            && !after.is_some_and(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
    })
}

fn visible_subcommands(command: &clap::Command) -> impl Iterator<Item = &clap::Command> {
    command
        .get_subcommands()
        .filter(|sub| !sub.is_hide_set() && sub.get_name() != "help")
}

/// Each visible option's spellings; mentioning any one documents it.
fn flags(command: &clap::Command) -> impl Iterator<Item = Vec<String>> + '_ {
    command
        .get_arguments()
        .filter(|arg| {
            !arg.is_hide_set()
                && !arg.is_positional()
                && !matches!(
                    arg.get_action(),
                    clap::ArgAction::Help | clap::ArgAction::HelpLong | clap::ArgAction::Version
                )
        })
        .map(|arg| {
            arg.get_long()
                .map(|long| format!("--{long}"))
                .into_iter()
                .chain(arg.get_short().map(|short| format!("-{short}")))
                .collect()
        })
}

fn forwards_arguments(command: &clap::Command) -> bool {
    command
        .get_arguments()
        .any(|arg| arg.is_positional() && arg.is_allow_hyphen_values_set())
        || command.get_subcommands().any(forwards_arguments)
}

fn command() -> clap::Command {
    let mut command = Cli::command();
    command.build();
    command
}

#[test]
fn docs_mirror_every_command_and_flag_is_in_cli_md() {
    fn walk(command: &clap::Command, path: &str, scope: &[&Section], missing: &mut Vec<String>) {
        for spellings in flags(command) {
            let mentioned = scope.iter().any(|section| {
                spellings
                    .iter()
                    .any(|flag| mentions_flag(&section.text, flag))
            });
            if !mentioned {
                missing.push(format!("{path} {}", spellings.join(" / ")));
            }
        }
        for sub in visible_subcommands(command) {
            let name = sub.get_name();
            let full = format!("{path} {name}");
            let named = scope.iter().any(|section| {
                section.text.contains(&full)
                    || section.spans.iter().any(|(_, span)| {
                        words(span).any(|word| {
                            word == name || sub.get_all_aliases().any(|alias| alias == word)
                        })
                    })
            });
            if !named {
                missing.push(format!("{path} {name}"));
            }
            walk(sub, &full, scope, missing);
        }
    }
    let doc = std::fs::read_to_string(DOC).expect("read docs/cli.md");
    let sections = sections(&doc);
    let root = command();
    let mut missing = Vec::new();
    for top in visible_subcommands(&root) {
        let name = top.get_name();
        let scope = scope(&sections, name);
        if scope.is_empty() {
            missing.push(format!("wt {name} (no heading names it)"));
            continue;
        }
        walk(top, &format!("wt {name}"), &scope, &mut missing);
    }
    assert!(
        missing.is_empty(),
        "commands and flags docs/cli.md does not mention under a heading naming the command:\n{}",
        missing.join("\n")
    );
}

#[test]
fn docs_mirror_cli_md_names_only_commands_and_flags_that_exist() {
    fn all_flags(command: &clap::Command, into: &mut Vec<String>) {
        for arg in command.get_arguments() {
            into.extend(
                arg.get_long_and_visible_aliases()
                    .into_iter()
                    .flatten()
                    .map(|long| format!("--{long}")),
            );
        }
        for sub in command.get_subcommands() {
            all_flags(sub, into);
        }
    }
    let doc = std::fs::read_to_string(DOC).expect("read docs/cli.md");
    let sections = sections(&doc);
    let root = command();
    let mut stale = Vec::new();
    for (before, span) in sections.iter().flat_map(|section| &section.spans) {
        // What a command prints is quoted the same way: `prints \`wt service running\``.
        let Some(rest) = span
            .strip_prefix("wt ")
            .filter(|_| !before.ends_with("prints "))
        else {
            continue;
        };
        let mut command = &root;
        for word in rest.split_whitespace() {
            let plain = word.starts_with(|c: char| c.is_ascii_lowercase() || c == '_')
                && word
                    .chars()
                    .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-' || c == '_');
            let takes_positionals = command.get_arguments().any(clap::Arg::is_positional);
            if !plain || !command.has_subcommands() || takes_positionals {
                break;
            }
            match command.find_subcommand(word) {
                Some(sub) => command = sub,
                None => {
                    stale.push(format!("`{span}`: no command {word:?}"));
                    break;
                }
            }
        }
    }
    for top in root.get_subcommands() {
        // A command that passes its arguments on unparsed takes any flag.
        if forwards_arguments(top) {
            continue;
        }
        let mut known = Vec::new();
        all_flags(top, &mut known);
        for section in scope(&sections, top.get_name()) {
            for span in &section.names {
                for flag in span
                    .split_whitespace()
                    .filter(|word| word.starts_with("--"))
                {
                    let flag = flag.trim_end_matches(|c: char| !c.is_ascii_alphanumeric());
                    let flag = flag.split('=').next().unwrap_or(flag);
                    if !known.iter().any(|known| known == flag) {
                        stale.push(format!(
                            "{}: `{span}` names {flag}, which wt {} does not take",
                            section.heading,
                            top.get_name()
                        ));
                    }
                }
            }
        }
    }
    stale.sort();
    stale.dedup();
    assert!(
        stale.is_empty(),
        "docs/cli.md names commands or flags wt does not have:\n{}",
        stale.join("\n")
    );
}
