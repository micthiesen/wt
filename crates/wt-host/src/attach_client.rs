//! The session client a suspended board hands its terminal to. It runs in
//! the terminal's process: the controller that chose the session may have no
//! terminal of its own.

use std::{future::Future, pin::Pin, time::Duration};

/// Runs tmux attach clients (and managed sign-ins) with the terminal's
/// stdin and stdout.
pub struct AttachClient;

impl wt_tui::SessionRunner for AttachClient {
    fn run(
        &self,
        command: wt_tui::HandoffCommand,
    ) -> Pin<Box<dyn Future<Output = Result<wt_tui::HandoffExit, String>>>> {
        Box::pin(attach(command))
    }
}

async fn attach(command: wt_tui::HandoffCommand) -> Result<wt_tui::HandoffExit, String> {
    let program = command.program.to_string_lossy().into_owned();
    let cwd = command.cwd.clone();
    let mut process = tokio::process::Command::new(command.program);
    for (name, value) in command.env {
        match value {
            Some(value) => process.env(name, value),
            None => process.env_remove(name),
        };
    }
    let mut child = process
        .args(command.args)
        .current_dir(command.cwd)
        .stdin(std::process::Stdio::inherit())
        .stdout(std::process::Stdio::inherit())
        .stderr(std::process::Stdio::piped())
        // The terminal drops a running client only when it quits.
        .kill_on_drop(true)
        .spawn()
        .map_err(|error| wt_platform::process::spawn_error_words(&program, Some(&cwd), &error))?;
    let mut stderr_tail = Vec::new();
    let stderr = child.stderr.take().ok_or("attach stderr pipe")?;
    let status = {
        let capture = forward_attach_stderr(stderr, std::io::stderr(), &mut stderr_tail);
        tokio::pin!(capture);
        let mut drained = false;
        let status = loop {
            tokio::select! {
                status = child.wait() => break status.map_err(|error| error.to_string())?,
                _ = &mut capture, if !drained => drained = true,
            }
        };
        // A descendant may inherit the pipe. It must not keep the board
        // suspended after the attach client has already exited.
        if !drained {
            let _ = tokio::time::timeout(Duration::from_millis(250), capture).await;
        }
        status
    };
    Ok(wt_tui::HandoffExit {
        code: status.code(),
        status: status.to_string(),
        stderr: wt_core::sanitize_terminal_text(&String::from_utf8_lossy(&stderr_tail)),
        term: std::env::var("TERM").ok(),
    })
}

/// Keep stderr visible during the handoff and retain a bounded diagnostic for
/// the board, which otherwise replaces that output as soon as attach fails.
async fn forward_attach_stderr(
    mut input: impl tokio::io::AsyncRead + Unpin,
    mut terminal: impl std::io::Write,
    tail: &mut Vec<u8>,
) -> std::io::Result<()> {
    use tokio::io::AsyncReadExt;
    const LIMIT: usize = 8 * 1024;
    let mut chunk = [0; 4096];
    loop {
        let count = input.read(&mut chunk).await?;
        if count == 0 {
            return Ok(());
        }
        tail.extend_from_slice(&chunk[..count]);
        if tail.len() > LIMIT {
            tail.drain(..tail.len() - LIMIT);
        }
        // A failed terminal write must not stop draining the child's pipe.
        let _ = terminal.write_all(&chunk[..count]);
        let _ = terminal.flush();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn attach_stderr_is_forwarded_in_full_but_only_keeps_a_bounded_tail() {
        let mut output = Vec::new();
        let mut tail = Vec::new();
        let mut diagnostic = vec![b'x'; 32 * 1024];
        diagnostic.extend_from_slice(b"\nno such session: missing\n");
        forward_attach_stderr(diagnostic.as_slice(), &mut output, &mut tail)
            .await
            .unwrap();
        assert_eq!(output, diagnostic);
        assert_eq!(tail, diagnostic[diagnostic.len() - 8 * 1024..]);
    }

    #[tokio::test]
    async fn a_failed_client_reports_its_code_and_sanitized_stderr() {
        let exit = attach(wt_tui::HandoffCommand {
            program: "sh".into(),
            args: vec![
                "-c".into(),
                "printf '\\033[31mno such session: missing\\033[0m\\n' >&2; exit 3".into(),
            ],
            cwd: std::env::temp_dir(),
            env: Vec::new(),
        })
        .await
        .unwrap();
        assert_eq!(exit.code, Some(3));
        assert_eq!(exit.status, "exit status: 3");
        assert!(
            exit.stderr.contains("no such session: missing"),
            "{}",
            exit.stderr
        );
        assert!(!exit.stderr.contains('\x1b'));
    }

    /// The controller's pinned variables reach the client, set or removed,
    /// whatever the terminal's own environment holds.
    #[tokio::test]
    async fn a_client_runs_with_the_variables_its_controller_pinned() {
        let exit = attach(wt_tui::HandoffCommand {
            program: "sh".into(),
            args: vec![
                "-c".into(),
                "printf '%s|%s' \"$TMUX_TMPDIR\" \"${HOME-unset}\" >&2".into(),
            ],
            cwd: std::env::temp_dir(),
            env: vec![
                ("TMUX_TMPDIR".into(), Some("/pinned/by/service".into())),
                ("HOME".into(), None),
            ],
        })
        .await
        .unwrap();
        assert_eq!(exit.stderr, "/pinned/by/service|unset");
    }

    #[tokio::test]
    async fn a_client_that_cannot_start_says_why() {
        let error = attach(wt_tui::HandoffCommand {
            program: "/nonexistent/wt-attach-client".into(),
            args: Vec::new(),
            cwd: std::env::temp_dir(),
            env: Vec::new(),
        })
        .await
        .unwrap_err();
        assert!(!error.is_empty());
    }
}
