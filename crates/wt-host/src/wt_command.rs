//! `:` on the board: wt's own CLI, run for its output. No shell is
//! involved, so the arguments are exactly the words the board split.
use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{Context, Result};
use wt_platform::process::{CommandSpec, ProcessError};
use wt_runtime::Target;
use wt_tui::{Board, Effect, MutationKind, UiModal, UiMutation, UiReply};

use wt_app_core::context::AppContext;

/// How long a command may run before it is killed.
pub const TIMEOUT: Duration = Duration::from_secs(60);
/// The most output the panel keeps; the rest is dropped and the panel says so.
const OUTPUT_LIMIT: usize = 512 * 1024;

/// What the sources read again once a command has finished: any domain a
/// source publishes, because a wt command can change any of them.
pub fn settling() -> Effect {
    Effect::Mutation(UiMutation {
        target: Target::board(None),
        kind: MutationKind::Unprojected {
            label: "wt command",
            domains: wt_tui::SETTLING_DOMAINS,
        },
    })
}

/// Run `wt <args>` in the checkout of `key`, or the main clone, with the
/// configuration this process loaded. Stdout and stderr are kept together in
/// the order they arrived.
pub async fn run(
    ctx: &AppContext,
    board: Option<&Board>,
    key: Option<String>,
    args: Vec<String>,
) -> Result<UiReply> {
    let cwd = match &key {
        Some(key) => {
            crate::controller_actions::checkout(ctx, board, key)
                .await?
                .path
        }
        None => ctx.config.paths.main_clone.clone(),
    };
    let executable = std::env::current_exe().context("find this wt executable")?;
    let inherited: BTreeMap<String, String> = std::env::vars().collect();
    let mut spec = CommandSpec::new(&executable).args(&args).cwd(cwd);
    spec.env = wt_app_core::harness::pinned_environment(
        &ctx.home,
        &ctx.cwd,
        ctx.config.repository_config.as_deref(),
        ctx.config.repo_name.as_deref(),
        Some(&executable),
        &inherited,
    )
    .into_iter()
    .map(|(name, value)| (name.into(), Some(value.into())))
    .chain([
        ("NO_COLOR".into(), Some("1".into())),
        ("TERM".into(), Some("dumb".into())),
    ])
    .collect();
    spec.timeout = TIMEOUT;
    spec.output_limit = OUTPUT_LIMIT;
    let capture = Arc::new(Mutex::new(Capture::default()));
    let sink = capture.clone();
    let result = ctx
        .processes
        .run_streaming(spec, &ctx.cancellation, move |_, bytes| {
            if let Ok(mut capture) = sink.lock() {
                capture.push(bytes);
            }
        })
        .await;
    let ending = match result {
        Ok(output) => {
            let status = match output.status.code() {
                Some(code) => format!("exit {code}"),
                None => "killed by a signal".to_owned(),
            };
            format!("{status} · {}", duration(output.elapsed))
        }
        Err(ProcessError::Timeout { .. }) => format!("killed after {}", duration(TIMEOUT)),
        Err(error) => return Err(error.into()),
    };
    let capture = std::mem::take(&mut *capture.lock().unwrap_or_else(|error| error.into_inner()));
    Ok(UiReply {
        modal: Some(UiModal::Log {
            title: format!("{} · {ending}", wt_tui::command_line(&args)),
            lines: capture.lines(),
            close_key: None,
            refresh: None,
        }),
        ..Default::default()
    })
}

#[derive(Default)]
struct Capture {
    bytes: Vec<u8>,
    truncated: bool,
}

impl Capture {
    fn push(&mut self, bytes: &[u8]) {
        let room = OUTPUT_LIMIT.saturating_sub(self.bytes.len());
        self.bytes
            .extend_from_slice(&bytes[..bytes.len().min(room)]);
        self.truncated |= bytes.len() > room;
    }

    fn lines(&self) -> Vec<String> {
        let mut lines: Vec<String> = String::from_utf8_lossy(&self.bytes)
            .lines()
            .map(wt_core::sanitize_terminal_line)
            .collect();
        if self.truncated {
            lines.push(format!("(output cut at {} KiB)", OUTPUT_LIMIT / 1024));
        }
        lines
    }
}

fn duration(elapsed: Duration) -> String {
    if elapsed < Duration::from_secs(10) {
        format!("{:.1}s", elapsed.as_secs_f64())
    } else {
        format!("{}s", elapsed.as_secs())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn capture_keeps_the_start_and_says_when_it_cut() {
        let mut capture = Capture::default();
        capture.push(b"one\r\ntwo\n");
        assert_eq!(capture.lines(), ["one", "two"]);
        capture.push(&vec![b'x'; OUTPUT_LIMIT]);
        let lines = capture.lines();
        assert_eq!(capture.bytes.len(), OUTPUT_LIMIT);
        assert_eq!(lines.last().unwrap(), "(output cut at 512 KiB)");
    }

    #[test]
    fn durations_read_like_a_stopwatch() {
        assert_eq!(duration(Duration::from_millis(420)), "0.4s");
        assert_eq!(duration(Duration::from_secs(60)), "60s");
    }
}
