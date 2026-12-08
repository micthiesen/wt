use std::path::PathBuf;

use serde::{Deserialize, Serialize};
use wt_config::EffectTag;
use wt_core::WorktreeRef;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ActionRunKind {
    Claude,
    Shell,
    Harness,
    Opencode,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ActionRunStatus {
    Running,
    Succeeded,
    /// Ended having done nothing on purpose (an `S` restack kept because an
    /// agent is at work): not a failure, and not a change either.
    Skipped,
    Failed,
    Killed,
    Ambiguous,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct IssueStatusExpectation {
    pub issue_id: String,
    pub status: String,
}

/// Optional refinement data for an argument-prompt value. Kept in durable
/// action metadata so a worker can update picker history after the TUI exits.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ActionArgHistory {
    pub value: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label_extract: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub launch_token: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ActionMeta {
    pub version: u32,
    pub slug: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub worktree_ref: Option<WorktreeRef>,
    pub run_id: String,
    /// Worktree identity used by the caller. Older TypeScript records omit it;
    /// those remain addressable by their slug under the per-slug lock.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub action_key: String,
    pub kind: ActionRunKind,
    pub action_id: String,
    pub action_name: String,
    pub prompt: String,
    pub affects: Vec<EffectTag>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub issue_status: Option<IssueStatusExpectation>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub arg_history: Option<ActionArgHistory>,
    /// `None` means a legacy/pending run. `Some(true)` means refinement was
    /// attempted successfully or no distinct label was available.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub history_refined: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub external: Option<bool>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub auto_fire_keys: Vec<String>,
    pub started_at: u64,
    #[serde(
        default,
        deserialize_with = "whole_milliseconds",
        skip_serializing_if = "Option::is_none"
    )]
    pub ended_at: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exit_code: Option<i32>,
    pub status: ActionRunStatus,
    #[serde(flatten)]
    pub extra: serde_json::Map<String, serde_json::Value>,
}

/// The TypeScript version wrote some end times with a fraction of a
/// millisecond; such a record is still a run to show.
fn whole_milliseconds<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<u64>, D::Error> {
    let Some(number) = Option::<serde_json::Number>::deserialize(deserializer)? else {
        return Ok(None);
    };
    number
        .as_u64()
        .or_else(|| {
            number
                .as_f64()
                .filter(|ms| ms.is_finite() && *ms >= 0.0)
                .map(|ms| ms as u64)
        })
        .map(Some)
        .ok_or_else(|| serde::de::Error::custom("not a time in milliseconds"))
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ActionRun {
    pub meta: ActionMeta,
    pub run_dir: PathBuf,
    pub command: Vec<String>,
    pub cwd: PathBuf,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ActionRunView {
    pub meta: ActionMeta,
    pub run_dir: PathBuf,
    pub lines: Vec<ActionOutputLine>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ActionOutputLine {
    pub stream: ActionStream,
    pub line: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ActionStream {
    Stdout,
    Stderr,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_fractional_end_time_from_the_typescript_version_still_reads() {
        let record = |ended: &str| {
            format!(
                r#"{{"version":1,"slug":"a","runId":"a-1","kind":"shell","actionId":"verify",
                "actionName":"Verify","prompt":"true","affects":[],"startedAt":1791561252564,
                "status":"failed"{ended},"exitCode":1}}"#
            )
        };
        let read = |ended: &str| serde_json::from_str::<ActionMeta>(&record(ended));
        assert_eq!(
            read(r#","endedAt":1791561343036.2288"#).unwrap().ended_at,
            Some(1_791_561_343_036)
        );
        assert_eq!(
            read(r#","endedAt":1791561343036"#).unwrap().ended_at,
            Some(1_791_561_343_036)
        );
        assert_eq!(read("").unwrap().ended_at, None);
        assert_eq!(read(r#","endedAt":null"#).unwrap().ended_at, None);
        assert!(read(r#","endedAt":-1.5"#).is_err());
    }
}
