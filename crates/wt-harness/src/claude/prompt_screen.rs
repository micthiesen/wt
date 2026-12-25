//! Claude Code's permission and plan dialogs: what a `PermissionRequest`
//! asks, as the board shows it, and the choices the dialog on screen offers.
//!
//! The hook input has the whole call but not the dialog's choices, and its
//! `permission_suggestions` do not match them: seen with 2.1.358, a dialog
//! offers a switch to auto mode the input leaves out, and words a directory
//! rule for the project that the input suggests for the session. So the
//! choices are read off the pane. Every form known here was captured from
//! 2.1.358 (`tests` below); a dialog or a label that does not fit one is
//! left for the person to answer in the session, never guessed at.

use serde_json::{Value, json};
use unicode_width::UnicodeWidthChar;
use wt_core::prompt::{
    Choice, ChoiceDoes, DetailLine, DetailMark, MAX_CHOICES, OpenPrompt, PromptBody, Question,
    QuestionOption,
};

/// The most lines and bytes of a call shown on the board. A longer one is
/// answered in the session, since part of it would go unseen.
const DETAIL_LINES: usize = 4_000;
const DETAIL_BYTES: usize = 256 * 1024;

/// What Claude Code tells the model for its own "No", so that a refusal
/// reads as the person's and not as a tool's error.
const REFUSED: &str = "The user doesn't want to proceed with this tool use. The tool use was \
     rejected (eg. if it was a file edit, the new_string was NOT written to the file).";

/// The choice wt adds after Claude Code's own: its dialog takes words with a
/// refusal through Tab on "No", which has no number.
const REFUSE_WITH_WORDS: &str = "No, and tell Claude what to do instead";

/// How a choice reaches Claude Code.
#[derive(Clone, Debug, PartialEq)]
pub(super) enum Route {
    /// The hook's `decision`.
    Decide(Value),
    /// The hook's refusal, with the person's words in it.
    Refuse,
    /// Its digit, pressed in the dialog.
    Press,
    /// Only the person, in the session.
    Open,
}

/// A dialog as read off the pane.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Dialog {
    /// The text between the call and the choices: why Claude Code asks.
    pub asks: Vec<String>,
    pub options: Vec<String>,
    /// Everything from the dialog's first rule down to its choices, without
    /// white space and side bars, so wrapping does not matter.
    body: String,
    /// Its heading says a subagent asks.
    pub from_agent: bool,
    /// Its first line; none when the dialog is taller than the pane.
    title: Option<String>,
    /// The lines under the title, above the call: a file, a description.
    head: Vec<String>,
    /// The call as drawn, between its two dotted rules.
    call: Vec<String>,
}

fn squeeze(text: &str) -> String {
    text.chars()
        .filter(|ch| !ch.is_whitespace() && !matches!(ch, '│' | '\u{200b}'))
        .collect()
}

fn is_rule(line: &str) -> bool {
    let line = line.trim();
    line.chars().count() >= 8 && line.chars().all(|ch| matches!(ch, '─' | '╌'))
}

/// `❯ 2. Yes, …` as (2, selected, column of the label, label).
fn option_line(line: &str) -> Option<(usize, bool, usize, &str)> {
    let trimmed = line.trim_start();
    let (selected, rest) = match trimmed.strip_prefix('❯') {
        Some(rest) => (true, rest.trim_start()),
        None => (false, trimmed),
    };
    let (number, label) = rest.split_once(". ")?;
    let number: usize = number.parse().ok()?;
    let label = label.trim();
    let column = line.chars().count() - rest.chars().count() + 2 + digits(number);
    (!label.is_empty() && (1..=MAX_CHOICES).contains(&number))
        .then_some((number, selected, column, label))
}

fn digits(number: usize) -> usize {
    number.to_string().len()
}

/// `↑ 24 more lines`, under the choices of a dialog taller than the pane.
fn says_more_above(line: &str) -> bool {
    line.trim()
        .strip_prefix("↑ ")
        .and_then(|rest| rest.split_once(" more line"))
        .is_some_and(|(count, end)| count.parse::<usize>().is_ok() && matches!(end, "" | "s"))
}

/// The numbered dialog at the bottom of `screen`, if one is there whole:
/// choices numbered from 1 with the cursor on one, above the line that says
/// Esc cancels. In a wide terminal Claude Code may show a panel (the changes,
/// a mod's pane) beside it.
pub(super) fn dialog(screen: &str) -> Option<Dialog> {
    dialog_in(screen).or_else(|| {
        let mut found = columns(screen)
            .into_iter()
            .filter_map(|column| dialog_in(&column));
        found.next().filter(|_| found.next().is_none())
    })
}

/// The parts of a screen that side bars running its whole height divide it
/// into; none when no bar does.
fn columns(screen: &str) -> Vec<String> {
    let rows: Vec<Vec<(usize, char)>> = screen
        .trim_end_matches('\n')
        .lines()
        .map(|line| {
            line.chars()
                .scan(0, |at, ch| {
                    let here = *at;
                    *at += ch.width().unwrap_or(0);
                    Some((here, ch))
                })
                .collect()
        })
        .collect();
    let bars = |row: &Vec<(usize, char)>| -> Vec<usize> {
        row.iter()
            .filter(|(_, ch)| *ch == '│')
            .map(|(at, _)| *at)
            .collect()
    };
    let Some(mut dividers) = rows.first().map(bars) else {
        return Vec::new();
    };
    for row in &rows[1..] {
        let here = bars(row);
        dividers.retain(|at| here.contains(at));
    }
    if dividers.is_empty() {
        return Vec::new();
    }
    let starts = std::iter::once(0).chain(dividers.iter().map(|at| at + 1));
    let ends = dividers.iter().copied().chain([usize::MAX]);
    starts
        .zip(ends)
        .map(|(start, end)| {
            rows.iter()
                .map(|row| {
                    row.iter()
                        .filter(|(at, _)| (start..end).contains(at))
                        .map(|(_, ch)| ch)
                        .collect::<String>()
                })
                .collect::<Vec<_>>()
                .join("\n")
        })
        .collect()
}

fn dialog_in(screen: &str) -> Option<Dialog> {
    let lines: Vec<&str> = screen.lines().map(str::trim_end).collect();
    let foot = lines.iter().rposition(|line| {
        let line = line.trim();
        line.ends_with("esc to cancel") && line.contains('·')
    })?;
    let first = lines[..foot]
        .iter()
        .rposition(|line| option_line(line).is_some_and(|(number, ..)| number == 1))?;
    let mut options: Vec<String> = Vec::new();
    let mut cursors = 0;
    let mut column = 0;
    let mut open = false;
    for line in &lines[first..foot] {
        if line.is_empty() || says_more_above(line) {
            open = false;
            continue;
        }
        if let Some((number, selected, at, label)) = option_line(line)
            && number == options.len() + 1
        {
            options.push(label.to_owned());
            cursors += usize::from(selected);
            column = at;
            open = true;
            continue;
        }
        let indent = line.chars().count() - line.trim_start().chars().count();
        // A label wrapped onto the next line. A plan's last choice has a key
        // hint there instead.
        if !open || indent < column {
            return None;
        }
        let text = line.trim();
        if text.starts_with("shift+tab ") {
            continue;
        }
        let label = options.last_mut()?;
        label.push(' ');
        label.push_str(text);
    }
    if options.len() < 2 || cursors != 1 {
        return None;
    }
    let after_call = lines[..first].iter().rposition(|line| is_rule(line))?;
    let mut asks: Vec<String> = Vec::new();
    let mut joined = false;
    for line in &lines[after_call + 1..first] {
        let text = line.trim().trim_start_matches('│').trim();
        if text.is_empty() {
            joined = false;
        } else if joined {
            let last = asks.last_mut()?;
            last.push(' ');
            last.push_str(text);
        } else {
            asks.push(text.to_owned());
            joined = true;
        }
    }
    // A dialog taller than the pane has its top above it.
    let top = lines[..first]
        .iter()
        .rposition(|line| is_rule(line) && line.contains('─'));
    let start = top.map_or(0, |top| top + 1);
    let dots: Vec<usize> = (start..first)
        .filter(|at| is_rule(lines[*at]) && lines[*at].contains('╌'))
        .collect();
    let rows = |from: usize, to: usize| -> Vec<String> {
        lines
            .get(from..to)
            .unwrap_or_default()
            .iter()
            .map(|line| (*line).to_owned())
            .collect()
    };
    let whole = top.is_some() && dots.len() >= 2;
    let (head, call) = match (whole, dots.first(), dots.last()) {
        (true, Some(first), Some(last)) => (rows(start + 1, *first), rows(first + 1, *last)),
        _ => Default::default(),
    };
    Some(Dialog {
        title: whole.then(|| lines[start].trim().to_owned()),
        head,
        call,
        asks,
        options,
        body: squeeze(&lines[start..first].join("\n")),
        from_agent: top
            .and_then(|_| lines.get(start))
            .is_some_and(|title| title.contains(" · from the ") && title.contains(" agent")),
    })
}

impl Dialog {
    /// The numbered lines of a file or, when `marked`, of a change, each with
    /// the rows it wraps onto and without white space. A change has a mark
    /// before the text of every row: `+`, `-` or a blank. None when a row does
    /// not fit that form.
    fn numbered(&self, marked: bool) -> Option<Vec<(char, String)>> {
        // Numbers are right-aligned: they all end in this column.
        let first = self.call.first()?;
        let blanks = first.chars().take_while(|ch| *ch == ' ').count();
        let digits = first[blanks..]
            .chars()
            .take_while(char::is_ascii_digit)
            .count();
        let end = blanks + digits;
        let mut out: Vec<(char, String)> = Vec::new();
        for row in &self.call {
            let gutter: String = row.chars().take(end).collect();
            let mut rest = row.chars().skip(end);
            if !matches!(rest.next(), None | Some(' ')) {
                return None;
            }
            let mark = if marked {
                rest.next().unwrap_or(' ')
            } else {
                ' '
            };
            if !matches!(mark, ' ' | '+' | '-') {
                return None;
            }
            let text = squeeze(&rest.collect::<String>());
            if gutter.trim().is_empty() {
                let (on, line) = out.last_mut()?;
                if *on != mark {
                    return None;
                }
                line.push_str(&text);
            } else {
                gutter.trim().parse::<usize>().ok()?;
                out.push((mark, text));
            }
        }
        Some(out)
    }

    /// Whether the change drawn is `old` replaced by `new`. The dialog draws
    /// whole lines with some around them; the strings may be parts of lines.
    fn draws_change(&self, old: &str, new: &str, all: bool) -> bool {
        let Some(rows) = self.numbered(true) else {
            return false;
        };
        let side = |without: char| -> String {
            rows.iter()
                .filter(|(mark, _)| *mark != without)
                .map(|(_, text)| text.as_str())
                .collect()
        };
        let (before, after) = (side('+'), side('-'));
        let (old, new) = (squeeze(old), squeeze(new));
        if old.is_empty() || old == new {
            return false;
        }
        if all {
            return before.replace(&old, &new) == after;
        }
        before.match_indices(&old).any(|(at, _)| {
            after
                .strip_prefix(&before[..at])
                .and_then(|rest| rest.strip_prefix(new.as_str()))
                == Some(&before[at + old.len()..])
        })
    }

    /// What must still be on the pane when a key is pressed in this dialog.
    fn rows(&self) -> Vec<String> {
        self.title
            .iter()
            .chain(&self.head)
            .chain(&self.call)
            .map(|row| row.trim().to_owned())
            .filter(|row| !row.is_empty())
            .collect()
    }

    /// Whether this is the dialog for the call: the start of its first line
    /// or the end of its last one is on screen, or the file it names.
    pub fn is_for(&self, detail: &[DetailLine]) -> bool {
        const PART: usize = 40;
        let texts: Vec<String> = detail
            .iter()
            .map(|line| match line.mark {
                // A path is shown shortened; an argument's name says nothing.
                DetailMark::Heading => {
                    squeeze(line.text.rsplit_once('/').map_or("", |(_, file)| file))
                }
                _ => squeeze(&line.text),
            })
            .filter(|text| !text.is_empty())
            .collect();
        let (Some(first), Some(last)) = (texts.first(), texts.last()) else {
            return true;
        };
        let start: String = first.chars().take(PART).collect();
        let skip = last.chars().count().saturating_sub(PART);
        let end: String = last.chars().skip(skip).collect();
        self.body.contains(&start) || self.body.contains(&end)
    }
}

/// Text with nothing hidden in it: a control, zero-width or
/// direction-changing character is written out, since it would make the
/// person approve something other than what they read.
fn visible(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for ch in text.chars() {
        match ch {
            '\t' => out.push_str("    "),
            '\u{200b}'..='\u{200f}'
            | '\u{202a}'..='\u{202e}'
            | '\u{2060}'..='\u{2069}'
            | '\u{feff}'
            | '\u{00ad}' => out.extend(ch.escape_unicode()),
            ch if ch.is_control() => out.extend(ch.escape_unicode()),
            ch => out.push(ch),
        }
    }
    out
}

fn line(mark: DetailMark, text: &str) -> DetailLine {
    DetailLine {
        mark,
        text: visible(text),
    }
}

fn text_of<'a>(input: &'a Value, key: &str) -> Option<&'a str> {
    input.get(key).and_then(Value::as_str)
}

/// The lines of `text`. A carriage return stays, and a line break at the
/// end is an empty last line, so that a change of either shows.
fn rows_of(text: &str) -> Vec<&str> {
    text.split('\n').collect()
}

/// The change an edit makes: the lines both texts share at their start and
/// end once, what goes and what comes between them.
fn change(old: &str, new: &str) -> Vec<DetailLine> {
    // A line break both end with is no change, and no line to show.
    let (old, new) = match (old.strip_suffix('\n'), new.strip_suffix('\n')) {
        (Some(old), Some(new)) => (old, new),
        _ => (old, new),
    };
    let (old, new): (Vec<_>, Vec<_>) = (rows_of(old), rows_of(new));
    let start = old.iter().zip(&new).take_while(|(a, b)| a == b).count();
    let end = old[start..]
        .iter()
        .rev()
        .zip(new[start..].iter().rev())
        .take_while(|(a, b)| a == b)
        .count();
    let marked = |mark, lines: &[&str]| -> Vec<DetailLine> {
        lines.iter().map(|text| line(mark, text)).collect()
    };
    [
        marked(DetailMark::Plain, &old[..start]),
        marked(DetailMark::Removed, &old[start..old.len() - end]),
        marked(DetailMark::Added, &new[start..new.len() - end]),
        marked(DetailMark::Plain, &old[old.len() - end..]),
    ]
    .concat()
}

/// The whole call: a command, a file change, or every argument by name.
fn detail(tool: &str, input: &Value) -> Vec<DetailLine> {
    let plain = |text: &str| {
        rows_of(text)
            .into_iter()
            .map(|one| line(DetailMark::Plain, one))
            .collect::<Vec<_>>()
    };
    match tool {
        "Bash" if text_of(input, "command").is_some() => {
            let mut lines = plain(text_of(input, "command").unwrap_or_default());
            for (key, says) in [
                ("run_in_background", "runs in the background"),
                ("dangerouslyDisableSandbox", "runs outside the sandbox"),
            ] {
                if input.get(key).and_then(Value::as_bool) == Some(true) {
                    lines.push(line(DetailMark::Heading, says));
                }
            }
            lines
        }
        "Edit" if text_of(input, "old_string").is_some() => {
            let mut lines = vec![line(
                DetailMark::Heading,
                text_of(input, "file_path").unwrap_or_default(),
            )];
            if input.get("replace_all").and_then(Value::as_bool) == Some(true) {
                lines.push(line(DetailMark::Heading, "every occurrence in the file"));
            }
            lines.extend(change(
                text_of(input, "old_string").unwrap_or_default(),
                text_of(input, "new_string").unwrap_or_default(),
            ));
            lines
        }
        "Write" if text_of(input, "content").is_some() => {
            let content = text_of(input, "content").unwrap_or_default();
            let mut lines = vec![line(
                DetailMark::Heading,
                text_of(input, "file_path").unwrap_or_default(),
            )];
            lines.extend(
                rows_of(content.strip_suffix('\n').unwrap_or(content))
                    .into_iter()
                    .map(|one| line(DetailMark::Added, one)),
            );
            lines
        }
        _ => input
            .as_object()
            .into_iter()
            .flatten()
            .flat_map(|(key, value)| {
                let text = match value {
                    Value::String(text) => text.clone(),
                    Value::Array(_) | Value::Object(_) => {
                        serde_json::to_string_pretty(value).unwrap_or_default()
                    }
                    other => other.to_string(),
                };
                let mut lines = vec![line(DetailMark::Heading, key)];
                lines.extend(plain(&text));
                lines
            })
            .collect(),
    }
}

fn questions(input: &Value) -> Option<Vec<Question>> {
    let asked = input.get("questions")?.as_array()?;
    asked
        .iter()
        .map(|question| {
            // Free-text and number questions carry a `kind` and no options.
            if text_of(question, "kind").is_some_and(|kind| kind != "choice") {
                return None;
            }
            Some(Question {
                header: visible(text_of(question, "header").unwrap_or_default()),
                text: visible(text_of(question, "question")?),
                multi: question
                    .get("multiSelect")
                    .and_then(Value::as_bool)
                    .unwrap_or(false),
                options: question
                    .get("options")?
                    .as_array()?
                    .iter()
                    .map(|option| {
                        Some(QuestionOption {
                            label: visible(text_of(option, "label")?),
                            description: visible(
                                text_of(option, "description").unwrap_or_default(),
                            ),
                            preview: text_of(option, "preview").map(|text| {
                                text.lines().map(visible).collect::<Vec<_>>().join("\n")
                            }),
                        })
                    })
                    .collect::<Option<Vec<_>>>()?,
            })
        })
        .collect()
}

/// The answers as Claude Code's own dialog records them: by question text,
/// labels joined by a comma, the person's own words as they are.
pub(super) fn answered_input(
    input: &Value,
    answers: &[wt_core::prompt::QuestionAnswer],
) -> Option<Value> {
    let asked = input.get("questions")?.as_array()?;
    let mut said = serde_json::Map::new();
    for (question, answer) in asked.iter().zip(answers) {
        let options = question.get("options")?.as_array()?;
        let mut parts = answer
            .options
            .iter()
            .map(|at| text_of(options.get(*at)?, "label").map(str::to_owned))
            .collect::<Option<Vec<_>>>()?;
        parts.extend(answer.own.as_ref().map(|own| own.trim().to_owned()));
        said.insert(
            text_of(question, "question")?.to_owned(),
            parts.join(", ").into(),
        );
    }
    let mut answered = input.clone();
    answered
        .as_object_mut()?
        .insert("answers".into(), Value::Object(said));
    Some(answered)
}

/// The hook's answer that refuses the call, with the person's words when
/// they gave some; without, it stops the turn as Claude Code's own "No"
/// does.
pub(super) fn refusal(words: Option<&str>) -> Value {
    match words {
        Some(words) => json!({
            "behavior": "deny",
            "message": format!("{REFUSED} To tell you how to proceed, the user said:\n{words}"),
        }),
        None => json!({
            "behavior": "deny",
            "interrupt": true,
            "message": format!(
                "{REFUSED} STOP what you are doing and wait for the user to tell you how to proceed."
            ),
        }),
    }
}

fn set_mode(mode: &str) -> Value {
    json!([{"type": "setMode", "mode": mode, "destination": "session"}])
}

/// What a "don't ask again for X" label names, when the call's suggestions
/// are exactly the rules for X. Anything else is not mapped.
fn rules_for(label: &str, suggestions: &Value) -> Option<Value> {
    let named = label
        .strip_prefix("Yes, and don't ask again for")?
        .trim_start_matches(':')
        .trim();
    let mut rules = Vec::new();
    for update in suggestions.as_array()? {
        if text_of(update, "type") != Some("addRules")
            || text_of(update, "behavior") != Some("allow")
        {
            return None;
        }
        for rule in update.get("rules")?.as_array()? {
            let content = text_of(rule, "ruleContent")?;
            rules.push(content.strip_prefix("domain:").unwrap_or(content));
        }
    }
    (!rules.is_empty() && rules.join(", ") == named).then(|| suggestions.clone())
}

fn permission_route(label: &str, suggestions: &Value) -> Route {
    let allow =
        |updates: Value| Route::Decide(json!({"behavior": "allow", "updatedPermissions": updates}));
    // Claude Code writes both apostrophes, by dialog.
    let label = label.replace('\u{2019}', "'");
    match label.as_str() {
        "Yes" => return Route::Decide(json!({"behavior": "allow"})),
        "No" => return Route::Decide(refusal(None)),
        "No, and tell Claude what to do differently" => return Route::Refuse,
        _ => {}
    }
    if let Some(rules) = rules_for(&label, suggestions) {
        return allow(rules);
    }
    if label.starts_with("Yes, and switch to auto mode") {
        return allow(set_mode("auto"));
    }
    if label.starts_with("Yes, and switch to accept edits") && label.contains("for this session") {
        return allow(set_mode("acceptEdits"));
    }
    Route::Press
}

fn plan_route(label: &str, input: &Value) -> Route {
    // An approval without the input is ignored and the dialog stays: a plan
    // needs a person, and `updatedInput` is how a hook says one answered.
    let approve = |mode: &str| {
        Route::Decide(json!({
            "behavior": "allow",
            "updatedInput": input,
            "updatedPermissions": set_mode(mode),
        }))
    };
    match label {
        "Yes, and use auto mode" => approve("auto"),
        "Yes, manually approve edits" => approve("default"),
        "Yes, and switch to BYPASS PERMISSIONS (no further prompts) for this session" => {
            approve("bypassPermissions")
        }
        "Tell Claude what to change" => Route::Refuse,
        _ => Route::Open,
    }
}

/// A prompt as wt shows it, and how each of its choices reaches Claude.
#[derive(Clone, Debug, PartialEq)]
pub(super) struct Read {
    pub prompt: OpenPrompt,
    /// One per [`OpenPrompt::choices`].
    pub routes: Vec<Route>,
    /// The dialog's own rows, down to its choices.
    rows: Vec<String>,
}

impl Read {
    /// The tmux format that holds while the pane still shows every row this
    /// was read from and offers `label` as choice `number`: tmux checks it
    /// and sends the key in one step, so a dialog that changed after the
    /// last look takes no key.
    pub fn press_condition(&self, number: usize, label: &str) -> Option<String> {
        let mut parts: Vec<String> = self
            .rows
            .iter()
            .map(|row| pattern(row))
            // The choice may wrap; its start does not.
            .chain([pattern(
                &format!("{number}. {label}")
                    .chars()
                    .take(30)
                    .collect::<String>(),
            )])
            .map(|pattern| format!("#{{C:{pattern}}}"))
            .collect();
        if self.rows.is_empty() {
            return None;
        }
        // In pairs, since tmux limits how deep formats nest.
        while parts.len() > 1 {
            parts = parts
                .chunks(2)
                .map(|pair| match pair {
                    [a, b] => format!("#{{&&:{a},{b}}}"),
                    one => one.concat(),
                })
                .collect();
        }
        parts.pop()
    }
}

/// The ask of one `PermissionRequest`.
#[derive(Clone, Debug)]
pub(super) struct Ask {
    pub tool: String,
    /// Set for a subagent's call. Claude Code shows such a dialog only once
    /// its hooks have returned, so no hook can answer it.
    pub agent: Option<String>,
    pub input: Value,
    suggestions: Value,
    about: Option<String>,
    detail: Vec<DetailLine>,
    too_long: Option<String>,
    /// The session's directory, which the dialog shows paths under without.
    cwd: String,
}

impl Ask {
    pub fn of(event: &Value) -> Option<Self> {
        let tool = text_of(event, "tool_name")?.to_owned();
        let input = event.get("tool_input")?.clone();
        let mut detail = match tool.as_str() {
            "AskUserQuestion" | "ExitPlanMode" => Vec::new(),
            tool => detail(tool, &input),
        };
        let mut bytes = 0;
        let keep = detail
            .iter()
            .take(DETAIL_LINES)
            .take_while(|line| {
                bytes += line.text.len() + 1;
                bytes <= DETAIL_BYTES
            })
            .count();
        let too_long = (keep < detail.len()).then(|| {
            format!(
                "{} more lines than wt shows; read it in the session",
                detail.len() - keep
            )
        });
        detail.truncate(keep);
        Some(Self {
            agent: event
                .get("agent_id")
                .filter(|id| !id.is_null())
                .map(|_| visible(text_of(event, "agent_type").unwrap_or("subagent"))),
            suggestions: event
                .get("permission_suggestions")
                .cloned()
                .unwrap_or_else(|| json!([])),
            about: (tool == "Bash")
                .then(|| text_of(&input, "description").map(visible))
                .flatten(),
            tool: visible(&tool),
            input,
            detail,
            too_long,
            cwd: text_of(event, "cwd").unwrap_or_default().to_owned(),
        })
    }

    pub fn is_question(&self) -> bool {
        self.tool == "AskUserQuestion"
    }

    /// Whether the dialog on screen is this ask's.
    pub fn is_on(&self, dialog: &Dialog) -> bool {
        if self.agent.is_some() != dialog.from_agent {
            return false;
        }
        if self.tool == "ExitPlanMode" {
            return dialog
                .asks
                .iter()
                .any(|line| line.contains("Would you like to proceed?"));
        }
        match self.is_whole_on(dialog) {
            // Several subagents ask at once, and Claude Code shows one.
            Some(whole) if self.agent.is_some() => whole,
            whole => whole == Some(true) || dialog.is_for(&self.detail),
        }
    }

    /// Whether the dialog shows exactly this call: its tool, its file and
    /// every character of it but the white space, which wrapping changes.
    /// None when it cannot be told: the top of the dialog is above the pane,
    /// or the tool's dialog is not one known here.
    fn is_whole_on(&self, dialog: &Dialog) -> Option<bool> {
        let title = dialog.title.as_deref()?;
        let input = |key| text_of(&self.input, key);
        let named = |name: &str| {
            title
                .strip_prefix(name)
                .is_some_and(|rest| rest.is_empty() || rest.starts_with([' ', '\t']))
        };
        let file = || {
            let path = input("file_path").unwrap_or_default();
            let shown = squeeze(&dialog.head.join(""));
            let under = path
                .strip_prefix(self.cwd.as_str())
                .and_then(|rest| rest.strip_prefix('/'));
            !shown.is_empty()
                && (shown == squeeze(path) || under.is_some_and(|rest| shown == squeeze(rest)))
        };
        let call = || squeeze(&dialog.call.join(""));
        Some(match self.tool.as_str() {
            "Bash" => named("Bash command") && call() == squeeze(input("command")?),
            "Edit" => {
                let all = self.input.get("replace_all").and_then(Value::as_bool) == Some(true);
                named("Edit file")
                    && file()
                    && dialog.draws_change(input("old_string")?, input("new_string")?, all)
            }
            "Write" => {
                named("Create file")
                    && file()
                    && dialog.numbered(false).is_some_and(|rows| {
                        rows.iter()
                            .map(|(_, text)| text.as_str())
                            .collect::<String>()
                            == squeeze(input("content").unwrap_or_default())
                    })
            }
            "WebFetch" => {
                // An address without a path is drawn with one.
                let (url, prompt) = (squeeze(input("url")?), squeeze(input("prompt")?));
                named("Fetch")
                    && ["", "/"]
                        .iter()
                        .any(|end| call() == format!("url:{url}{end}prompt:{prompt}"))
            }
            _ => return None,
        })
    }

    /// The prompt with the choices `dialog` offers, or, without one, with
    /// what is asked and the word that it is answered in the session.
    pub fn read(&self, id: &str, asked_at: i64, dialog: Option<&Dialog>) -> Read {
        const UNREAD: &str = "wt cannot read this prompt's choices";
        let prompt = |body, open_only: Option<String>| OpenPrompt {
            id: id.to_owned(),
            tool: self.tool.clone(),
            agent: self.agent.clone(),
            asked_at,
            body,
            open_only,
        };
        if self.is_question() {
            let asked = questions(&self.input).filter(|asked| {
                let mut texts: Vec<_> = asked.iter().map(|one| &one.text).collect();
                texts.sort();
                texts.dedup();
                // The answers are keyed by the question's text.
                !asked.is_empty()
                    && texts.len() == asked.len()
                    && asked
                        .iter()
                        .all(|one| (1..MAX_CHOICES).contains(&one.options.len()))
            });
            let why = match (&asked, &self.agent) {
                (None, _) => Some("wt cannot answer this form of question".to_owned()),
                (_, Some(_)) => Some("a subagent asks this".to_owned()),
                _ => None,
            };
            let body = PromptBody::Questions {
                questions: asked.unwrap_or_default(),
            };
            return Read {
                prompt: prompt(body, why),
                routes: Vec::new(),
                rows: Vec::new(),
            };
        }
        let labels = dialog
            .map(|dialog| dialog.options.as_slice())
            .unwrap_or(&[]);
        let plan = self.tool == "ExitPlanMode";
        // A key answers whatever dialog is up, so only one that shows the
        // whole call may get it.
        let press = dialog.is_some_and(|dialog| self.is_whole_on(dialog) == Some(true));
        let mut routes: Vec<Route> = labels
            .iter()
            .map(|label| {
                let route = if plan {
                    plan_route(label, &self.input)
                } else {
                    permission_route(label, &self.suggestions)
                };
                match route {
                    // No hook waits for a subagent's ask, and words cannot be
                    // pressed.
                    Route::Refuse if self.agent.is_some() => Route::Open,
                    Route::Decide(_) if self.agent.is_some() && !plan => Route::Press,
                    Route::Decide(_) if self.agent.is_some() => Route::Open,
                    route => route,
                }
            })
            .map(|route| match route {
                Route::Press if !press => Route::Open,
                route => route,
            })
            .collect();
        let mut choices: Vec<Choice> = labels
            .iter()
            .zip(&routes)
            .map(|(label, route)| Choice {
                label: visible(label),
                does: match route {
                    Route::Decide(_) | Route::Press => ChoiceDoes::Send,
                    Route::Refuse => ChoiceDoes::Write,
                    Route::Open => ChoiceDoes::Open,
                },
            })
            .collect();
        if !plan
            && self.agent.is_none()
            && !labels.is_empty()
            && labels.len() < MAX_CHOICES
            && !routes.contains(&Route::Refuse)
        {
            routes.push(Route::Refuse);
            choices.push(Choice {
                label: REFUSE_WITH_WORDS.into(),
                does: ChoiceDoes::Write,
            });
        }
        let why = self.too_long.clone().or_else(|| {
            if labels.is_empty() {
                Some(UNREAD.to_owned())
            } else {
                None
            }
        });
        let body = if plan {
            PromptBody::Plan {
                plan: text_of(&self.input, "plan")
                    .unwrap_or_default()
                    .lines()
                    .map(visible)
                    .collect::<Vec<_>>()
                    .join("\n"),
                choices,
            }
        } else {
            PromptBody::Permission {
                about: self.about.clone(),
                detail: self.detail.clone(),
                asks: dialog
                    .map(|dialog| dialog.asks.iter().map(|text| visible(text)).collect())
                    .unwrap_or_default(),
                choices,
            }
        };
        Read {
            prompt: prompt(body, why),
            routes,
            rows: dialog.map(Dialog::rows).unwrap_or_default(),
        }
    }
}

/// `text` as an fnmatch pattern a tmux format can hold. A character either
/// of them reads as syntax matches any one; those beyond ASCII match
/// anything, since the pane may hold them otherwise.
fn pattern(text: &str) -> String {
    let mut out = String::new();
    for ch in text.chars() {
        if ch.is_ascii_alphanumeric() || matches!(ch, ' ' | '.' | '-' | '_' | '/') {
            out.push(ch);
        } else if ch.is_ascii() {
            out.push('?');
        } else if !out.ends_with('*') {
            out.push('*');
        }
    }
    out.trim_end().to_owned()
}

#[cfg(test)]
#[path = "prompt_screen_tests.rs"]
mod tests;
