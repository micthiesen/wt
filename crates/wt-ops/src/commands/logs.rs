use anyhow::{Context, Result};
use clap::Args;
use regex::Regex;
use std::{
    io::IsTerminal,
    path::{Path, PathBuf},
    process::Stdio,
    time::SystemTime,
};
use wt_app_core::context::AppContext;

#[derive(Debug, Clone, Args, Default)]
pub struct LogsArgs {
    /// Show this worktree's latest destroy log, by slug or ID; a removed
    /// worktree by its slug or the ID it held last (default: the newest
    /// destroy log of any worktree).
    pub slug: Option<String>,
    /// Print the last 200 lines and exit instead of following the log. This
    /// is the default when stdout is not a terminal.
    #[arg(long)]
    pub no_follow: bool,
}

/// The last `count` lines of `text`, as `tail -n` prints them.
fn last_lines(text: &str, count: usize) -> &str {
    let body = text.strip_suffix('\n').unwrap_or(text);
    match body.rmatch_indices('\n').nth(count.saturating_sub(1)) {
        Some((index, _)) => &text[index + 1..],
        None => text,
    }
}

pub async fn run(context: &AppContext, args: &LogsArgs) -> Result<i32> {
    // A removed worktree's logs are kept: its last number names it too.
    let slug = match args.slug.as_deref() {
        Some(slug) => Some(
            super::resolve::slug_of_last_id(context, slug)
                .await
                .unwrap_or_else(|| slug.to_owned()),
        ),
        None => None,
    };
    let Some(path) = latest(context, slug.as_deref()).await? else {
        eprintln!(
            "No destroy logs{}.\nSession routing: wt agent ls; application logs: {}",
            args.slug
                .as_ref()
                .map(|slug| format!(" for {slug}"))
                .unwrap_or_default(),
            context.config.paths.app_log_dir.display()
        );
        return Ok(1);
    };
    eprintln!("→ {}", path.display());
    // Following never ends on its own, which holds a pipe or an agent's tool
    // call open until something kills it.
    if args.no_follow || !std::io::stdout().is_terminal() {
        let bytes = tokio::fs::read(&path)
            .await
            .with_context(|| format!("read {}", path.display()))?;
        print!("{}", last_lines(&String::from_utf8_lossy(&bytes), 200));
        return Ok(0);
    }
    // This is an intentionally long-lived streaming child. Capturing it with
    // ProcessRunner would buffer an unbounded log rather than stream to the user.
    let mut command = tokio::process::Command::new("tail");
    command
        .args(["-n", "200", "-F"])
        .arg(path)
        .stdin(Stdio::null())
        .stdout(Stdio::inherit())
        .stderr(Stdio::inherit())
        .kill_on_drop(true);
    #[cfg(unix)]
    command.process_group(0);
    let mut child = command.spawn().context("start destroy-log tail")?;
    let status = tokio::select! {
        biased;
        _ = context.cancellation.cancelled() => {
            child.start_kill().context("stop destroy-log tail")?;
            child.wait().await.context("reap destroy-log tail")?;
            return Ok(0);
        }
        status = child.wait() => status.context("wait for destroy-log tail")?,
    };
    Ok(status.code().unwrap_or(1))
}

async fn entries(path: &Path) -> Result<Option<tokio::fs::ReadDir>> {
    match tokio::fs::read_dir(path).await {
        Ok(entries) => Ok(Some(entries)),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error).with_context(|| format!("read logs in {}", path.display())),
    }
}

async fn consider(path: PathBuf, best: &mut Option<(SystemTime, PathBuf)>) -> Result<()> {
    let metadata = match tokio::fs::metadata(&path).await {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error).with_context(|| format!("inspect log {}", path.display())),
    };
    if metadata.is_file() {
        let modified = metadata.modified()?;
        if best
            .as_ref()
            .is_none_or(|(previous, _)| modified > *previous)
        {
            *best = Some((modified, path));
        }
    }
    Ok(())
}

pub async fn latest(context: &AppContext, slug: Option<&str>) -> Result<Option<PathBuf>> {
    let mut best = None;
    let legacy = Regex::new(r"^(.+)-\d{4}-\d{2}-\d{2}T.*\.log$").expect("constant regex");
    if let Some(mut entries) = entries(&context.config.paths.log_dir).await? {
        while let Some(entry) = entries.next_entry().await? {
            let name = entry.file_name();
            let name = name.to_string_lossy();
            if let Some(captures) = legacy.captures(&name)
                && slug.is_none_or(|slug| {
                    captures
                        .get(1)
                        .is_some_and(|matched| matched.as_str() == slug)
                })
            {
                consider(entry.path(), &mut best).await?;
            }
        }
    }
    if let Some(mut entries) = entries(&context.config.paths.lock_dir.join("destroy-jobs")).await? {
        while let Some(entry) = entries.next_entry().await? {
            let path = entry.path();
            if path.extension().is_none_or(|ext| ext != "json") {
                continue;
            }
            match entry.metadata().await {
                Ok(metadata) if metadata.len() <= 64 * 1024 => {}
                Ok(_) => continue,
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
                Err(error) => return Err(error.into()),
            }
            let bytes = match tokio::fs::read(&path).await {
                Ok(bytes) => bytes,
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
                Err(error) => return Err(error.into()),
            };
            // One unreadable record must not hide every other job's log.
            let Ok(record) = serde_json::from_slice::<serde_json::Value>(&bytes) else {
                continue;
            };
            if slug.is_none_or(|slug| {
                record
                    .pointer("/target/key")
                    .and_then(|value| value.as_str())
                    == Some(slug)
            }) {
                // Stored JSON cannot redirect a log reader outside the job directory.
                consider(path.with_extension("log"), &mut best).await?;
            }
        }
    }
    Ok(best.map(|(_, path)| path))
}

#[cfg(test)]
mod tests {
    use super::*;
    use wt_app_core::test_support::CommandFixture;

    #[tokio::test]
    async fn retained_logs_resolve_exact_slugs_without_a_live_worktree() {
        let fixture = CommandFixture::new().await.unwrap();
        let logs = &fixture.ctx.config.paths.log_dir;
        tokio::fs::create_dir_all(logs).await.unwrap();
        let wanted = logs.join("gone-2026-10-09T10-00-00.log");
        tokio::fs::write(&wanted, "old checkout removed")
            .await
            .unwrap();
        tokio::fs::write(logs.join("gone-longer-2026-10-09T11-00-00.log"), "neighbor")
            .await
            .unwrap();
        assert_eq!(
            latest(&fixture.ctx, Some("gone")).await.unwrap(),
            Some(wanted)
        );
        let jobs = fixture.ctx.config.paths.lock_dir.join("destroy-jobs");
        tokio::fs::create_dir_all(&jobs).await.unwrap();
        tokio::fs::write(
            jobs.join("1-a.json"),
            r#"{"target":{"key":"removed"},"logPath":"/tmp/untrusted"}"#,
        )
        .await
        .unwrap();
        tokio::fs::write(jobs.join("0-corrupt.json"), "{not json")
            .await
            .unwrap();
        let retained = jobs.join("1-a.log");
        tokio::fs::write(&retained, "done").await.unwrap();
        assert_eq!(
            latest(&fixture.ctx, Some("removed")).await.unwrap(),
            Some(retained)
        );
        assert_eq!(latest(&fixture.ctx, Some("missing")).await.unwrap(), None);
        // Printing without following ends by itself; a follow would hang here.
        let printed = tokio::time::timeout(
            std::time::Duration::from_secs(30),
            run(
                &fixture.ctx,
                &LogsArgs {
                    slug: Some("removed".into()),
                    no_follow: true,
                },
            ),
        )
        .await
        .expect("--no-follow must not follow the log");
        assert_eq!(printed.unwrap(), 0);
        assert_eq!(last_lines("a\nb\nc\n", 2), "b\nc\n");
        assert_eq!(last_lines("a\nb\nc", 2), "b\nc");
        assert_eq!(last_lines("a\nb\n", 5), "a\nb\n");
        assert_eq!(last_lines("only", 1), "only");
        assert_eq!(last_lines("", 3), "");
        assert_eq!(
            run(
                &fixture.ctx,
                &LogsArgs {
                    slug: Some("missing".into()),
                    no_follow: true,
                },
            )
            .await
            .unwrap(),
            1
        );
        fixture.close().await.unwrap();
    }
}
