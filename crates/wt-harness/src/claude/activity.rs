use std::collections::HashMap;

use serde_json::Value;

use super::transcript::{parse_timestamp_ms, strip_ansi};

/// Reads a Claude transcript incrementally and reports the time of each entry
/// that carries visible activity. Tool results count when their call (or, for
/// a parallel batch of calls, the last of them) completes, which needs the
/// pending calls as state.
#[derive(Clone, Debug, Default)]
pub struct ClaudeActivityClock {
    next_batch: u64,
    /// Pending tool call id to the batch it belongs to, if any.
    tools: HashMap<String, Option<u64>>,
    /// Results each batch still waits for.
    batches: HashMap<u64, usize>,
}

impl ClaudeActivityClock {
    /// The entry's time when it counts as activity. A missing or unreadable
    /// timestamp reads as 0.
    pub fn observe_line(&mut self, line: &str) -> Option<i64> {
        let event = serde_json::from_str::<Value>(line).ok()?;
        self.observe(&event)
    }

    pub fn observe(&mut self, event: &Value) -> Option<i64> {
        let ts = event
            .get("timestamp")
            .and_then(Value::as_str)
            .and_then(parse_timestamp_ms)
            .unwrap_or(0);
        self.counts(event).then_some(ts)
    }

    fn counts(&mut self, event: &Value) -> bool {
        match event.get("type").and_then(Value::as_str) {
            Some("assistant") => event
                .get("message")
                .is_some_and(|message| self.assistant(message)),
            Some("user") => {
                if event.get("isCompactSummary").and_then(Value::as_bool) == Some(true) {
                    return false;
                }
                match event
                    .get("message")
                    .and_then(|message| message.get("content"))
                {
                    Some(Value::String(text)) => user_text_counts(text),
                    Some(Value::Array(blocks)) => {
                        let mut counted = false;
                        for block in blocks {
                            counted |= match block.get("type").and_then(Value::as_str) {
                                Some("text") => block
                                    .get("text")
                                    .and_then(Value::as_str)
                                    .is_some_and(user_text_counts),
                                Some("tool_result") => self.tool_result(block),
                                _ => false,
                            };
                        }
                        counted
                    }
                    _ => false,
                }
            }
            Some("system") => match event.get("subtype").and_then(Value::as_str) {
                Some("compact_boundary") => true,
                Some("away_summary") => event
                    .get("content")
                    .and_then(Value::as_str)
                    .is_some_and(|content| has_visible_line(&strip_recap_hint(content))),
                _ => false,
            },
            Some("attachment") => {
                let field = |name| {
                    event
                        .get("attachment")
                        .and_then(|a| a.get(name))
                        .and_then(Value::as_str)
                };
                field("type") == Some("queued_command")
                    && field("commandMode") == Some("prompt")
                    && field("prompt").is_some_and(|prompt| {
                        let joined = prompt.split_whitespace().collect::<Vec<_>>().join(" ");
                        !sanitize(&joined).is_empty()
                    })
            }
            _ => false,
        }
    }

    fn assistant(&mut self, message: &Value) -> bool {
        let Some(blocks) = message.get("content").and_then(Value::as_array) else {
            return false;
        };
        let bulk = |block: &&Value| {
            block.get("type").and_then(Value::as_str) == Some("tool_use")
                && !is_detailed_tool(block.get("name").and_then(Value::as_str).unwrap_or("?"))
        };
        // Two or more ordinary calls in one message settle together.
        let batch = (blocks.iter().filter(bulk).count() >= 2).then(|| {
            self.next_batch = self.next_batch.wrapping_add(1);
            let waiting = blocks
                .iter()
                .filter(bulk)
                .filter(|block| block.get("id").and_then(Value::as_str).is_some())
                .count();
            (self.next_batch, waiting)
        });
        let mut counted = false;
        for block in blocks {
            match block.get("type").and_then(Value::as_str) {
                Some("text") => {
                    counted |= block
                        .get("text")
                        .and_then(Value::as_str)
                        .is_some_and(has_visible_line);
                }
                Some("thinking") => {
                    counted |= block.get("thinking").and_then(Value::as_str).is_some();
                }
                Some("tool_use") => {
                    counted = true;
                    let id = block.get("id").and_then(Value::as_str).unwrap_or_default();
                    if !id.is_empty() {
                        let shared = batch.filter(|_| bulk(&block)).map(|(batch, _)| batch);
                        self.tools.insert(id.to_owned(), shared);
                    }
                }
                _ => {}
            }
        }
        if let Some((batch, waiting)) = batch
            && waiting > 0
        {
            self.batches.insert(batch, waiting);
        }
        counted
    }

    fn tool_result(&mut self, block: &Value) -> bool {
        let Some(id) = block.get("tool_use_id").and_then(Value::as_str) else {
            return false;
        };
        // A result whose call was never seen still counts.
        let Some(Some(batch)) = self.tools.remove(id) else {
            return true;
        };
        let Some(waiting) = self.batches.get_mut(&batch) else {
            return true;
        };
        *waiting = waiting.saturating_sub(1);
        if *waiting > 0 {
            return false;
        }
        self.batches.remove(&batch);
        true
    }
}

fn user_text_counts(text: &str) -> bool {
    let start = text.trim_start();
    if text.starts_with("[Request interrupted") || start.starts_with("<task-notification>") {
        return true;
    }
    if text.starts_with("Base directory for this skill:")
        || start.starts_with("# /")
        || start.starts_with("<local-command-caveat>")
    {
        return false;
    }
    if start.starts_with("<local-command-stdout>") {
        return between_tags(text, "local-command-stdout")
            .map(str::trim)
            .is_some_and(has_visible_line);
    }
    if start.starts_with("<command-")
        && let Some(name) = between_tags(text, "command-name")
    {
        let args = between_tags(text, "command-args").unwrap_or("").trim();
        return has_visible_line(&format!("{} {args}", name.trim()));
    }
    has_visible_line(text)
}

fn is_detailed_tool(name: &str) -> bool {
    matches!(
        name,
        "Edit" | "Write" | "MultiEdit" | "NotebookEdit" | "Task"
    )
}

fn between_tags<'a>(text: &'a str, tag: &str) -> Option<&'a str> {
    let open = format!("<{tag}>");
    let close = format!("</{tag}>");
    let start = text.find(&open)? + open.len();
    let end = text[start..].find(&close)? + start;
    Some(&text[start..end])
}

/// A line left once terminal control data is stripped.
fn has_visible_line(text: &str) -> bool {
    text.lines()
        .any(|line| !sanitize(line).trim_end().is_empty())
}

fn sanitize(input: &str) -> String {
    let mut value = strip_ansi(input);
    if let Some(last_cr) = value.rfind('\r') {
        value = value[last_cr + 1..].to_owned();
    }
    value
        .replace('\t', " ")
        .chars()
        .filter(|c| {
            let n = *c as u32;
            !((n <= 0x08) || (n == 0x0b) || (n == 0x0c) || (0x0e..=0x1f).contains(&n) || n == 0x7f)
        })
        .collect()
}

fn strip_recap_hint(s: &str) -> String {
    let lower = s.to_ascii_lowercase();
    lower
        .rfind("(disable recaps in ")
        .map(|i| s[..i].trim_end().to_owned())
        .unwrap_or_else(|| s.to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    const T0: i64 = 1_786_236_000_000;

    #[test]
    fn a_tool_result_counts_at_its_own_time() {
        let mut clock = ClaudeActivityClock::default();
        let call = clock.observe_line(r#"{"type":"assistant","timestamp":"2026-08-09T00:40:00Z","message":{"content":[{"type":"text","text":"\u001b[31mhello\u001b[0m"},{"type":"tool_use","id":"t1","name":"Bash","input":{"command":"echo hi"}}]}}"#);
        assert_eq!(call, Some(T0));
        let done = clock.observe_line(r#"{"type":"user","timestamp":"2026-08-09T00:40:01Z","message":{"content":[{"type":"tool_result","tool_use_id":"t1","content":"done"}]}}"#);
        assert_eq!(done, Some(T0 + 1_000));
    }

    #[test]
    fn a_parallel_batch_counts_when_its_last_result_lands() {
        let mut clock = ClaudeActivityClock::default();
        assert!(clock.observe_line(r#"{"type":"assistant","timestamp":"2026-08-09T00:40:00Z","message":{"content":[{"type":"tool_use","id":"a","name":"Bash","input":{"command":"one"}},{"type":"tool_use","id":"b","name":"Read","input":{"file_path":"a.rs"}},{"type":"tool_use","id":"c","name":"Edit","input":{"file_path":"b.rs"}}]}}"#).is_some());
        let first = clock.observe_line(r#"{"type":"user","timestamp":"2026-08-09T00:40:01Z","message":{"content":[{"type":"tool_result","tool_use_id":"a"}]}}"#);
        assert_eq!(first, None);
        let last = clock.observe_line(r#"{"type":"user","timestamp":"2026-08-09T00:40:02Z","message":{"content":[{"type":"tool_result","tool_use_id":"b"}]}}"#);
        assert_eq!(last, Some(T0 + 2_000));
        assert!(clock.batches.is_empty());
        let edit = clock.observe_line(r#"{"type":"user","timestamp":"2026-08-09T00:40:03Z","message":{"content":[{"type":"tool_result","tool_use_id":"c"}]}}"#);
        assert_eq!(edit, Some(T0 + 3_000));
        let orphan = clock.observe_line(
            r#"{"type":"user","message":{"content":[{"type":"tool_result","tool_use_id":"outside"}]}}"#,
        );
        assert_eq!(orphan, Some(0));
    }

    #[test]
    fn noise_and_compaction_summaries_are_not_activity() {
        fn require_send<T: Send>() {}
        require_send::<ClaudeActivityClock>();
        let mut clock = ClaudeActivityClock::default();
        for quiet in [
            r#"{"type":"user","message":{"content":"Base directory for this skill: /tmp"}}"#,
            r#"{"type":"user","isCompactSummary":true,"message":{"content":"ignore"}}"#,
            r#"{"type":"user","message":{"content":"<local-command-stdout>  </local-command-stdout>"}}"#,
            r#"{"type":"system","subtype":"away_summary","content":"(disable recaps in /config)"}"#,
            r#"{"type":"user","message":{"content":"\u001b[0m"}}"#,
            r#"{"type":"summary","summary":"title"}"#,
        ] {
            assert_eq!(clock.observe_line(quiet), None, "{quiet}");
        }
        for counted in [
            r#"{"type":"user","message":{"content":"<command-name>/compact</command-name><command-args>now</command-args>"}}"#,
            r#"{"type":"user","message":{"content":"<task-notification><summary>Monitor event: \"CI\"</summary></task-notification>"}}"#,
            r#"{"type":"system","subtype":"away_summary","content":"done. (disable recaps in /config)"}"#,
            r#"{"type":"system","subtype":"compact_boundary"}"#,
        ] {
            assert_eq!(clock.observe_line(counted), Some(0), "{counted}");
        }
    }
}
