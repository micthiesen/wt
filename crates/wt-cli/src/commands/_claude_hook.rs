//! `wt _claude-hook`: the Claude Code hook command.
//!
//! `record --dir <dir>` is the recorder wt installs, through a settings
//! file passed with `claude --settings`, for every session it launches or
//! resumes (`wt_harness::claude_hooks`). Anything else is the no-op older
//! wt releases' hooks call, which must keep working through an update.
//!
//! It runs on every hook event, before any configuration is loaded, prints
//! nothing (a `UserPromptSubmit` hook's output reaches the model) and always
//! exits 0: a failed record leaves the snapshot as it was, and wt reads the
//! registry alone then.

use clap::Args;

#[derive(Debug, Clone, Args, Default)]
pub struct ClaudeHookArgs {
    #[arg(allow_hyphen_values = true, trailing_var_arg = true)]
    pub args: Vec<String>,
}

/// The snapshot directory of a `record --dir <dir>` invocation.
fn record_dir(args: &[String]) -> Option<&str> {
    match args {
        [record, flag, dir, ..] if record == "record" && flag == "--dir" && !dir.is_empty() => {
            Some(dir)
        }
        _ => None,
    }
}

pub async fn run(args: &ClaudeHookArgs) -> anyhow::Result<i32> {
    if let Some(dir) = record_dir(&args.args) {
        // The hook command execs this binary, so its parent is Claude Code.
        // SAFETY: getppid has no preconditions and cannot fail.
        let pid = u32::try_from(unsafe { libc::getppid() }).unwrap_or(0);
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |elapsed| {
                i64::try_from(elapsed.as_millis()).unwrap_or(i64::MAX)
            });
        let _ = wt_harness::claude_hooks::record(
            std::path::Path::new(dir),
            std::io::stdin().lock(),
            pid,
            now,
        );
    }
    Ok(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn accepts_legacy_register_and_unregister_arguments() {
        let command = ClaudeHookArgs::augment_args(clap::Command::new("_claude-hook"));
        assert!(
            command
                .clone()
                .try_get_matches_from(["_claude-hook", "register", "--path", "/tmp/a"])
                .is_ok()
        );
        assert!(
            command
                .try_get_matches_from(["_claude-hook", "unregister", "--slug", "x"])
                .is_ok()
        );
    }

    #[test]
    fn only_a_record_with_a_directory_records() {
        let args = |words: &[&str]| {
            words
                .iter()
                .map(|word| (*word).to_owned())
                .collect::<Vec<_>>()
        };
        assert_eq!(
            record_dir(&args(&["record", "--dir", "/c/h"])),
            Some("/c/h")
        );
        assert_eq!(record_dir(&args(&["record"])), None);
        assert_eq!(record_dir(&args(&["register", "--path", "/tmp/a"])), None);
        assert_eq!(record_dir(&args(&["record", "--dir", ""])), None);
    }
}
