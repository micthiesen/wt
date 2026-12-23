//! Bounded app-log backfill and manager reports for the attention feed.
use std::{
    collections::HashMap,
    fs::File,
    io::{BufRead, BufReader, Read, Seek, SeekFrom},
    os::unix::fs::{FileExt, MetadataExt},
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::{Duration, SystemTime},
};

use notify::Watcher;
use serde_json::Value;
use time::{OffsetDateTime, format_description::well_known::Rfc3339};
use wt_board::AttentionLine;
use wt_core::{Domain, feed::FeedEvent};
use wt_runtime::{LeafHandle, Persistence, RefreshPolicy, SourceSpec, TaskScope, start_source};

use wt_app_core::feeds::{MAX_ATTENTION, REPEAT_WINDOW_MS, collapse_repeats};

/// How much of one day's log is read. A busy day logs about 2 MiB, most
/// of it lines no feed shows.
const MAX_DAY_BYTES: u64 = 8 * 1024 * 1024;

/// How many feed lines, with origin fetches folded, the attention feed is
/// derived from.
const MAX_LINES: usize = 500;

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ActivitySnapshot {
    pub attention: Vec<AttentionLine>,
}

/// One feed line read back from the app log or the manager's reports.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct LogLine {
    at_ms: u64,
    level: String,
    channel: String,
    source: String,
    id: Option<wt_core::WorktreeId>,
    text: String,
    event: Option<FeedEvent>,
    /// Earlier origin fetches folded into this one.
    folded: usize,
}

impl LogLine {
    fn feed_event(&self) -> FeedEvent {
        self.event
            .clone()
            .unwrap_or_else(|| FeedEvent::classify(&self.level, &self.text))
    }

    fn reports(&self) -> usize {
        1 + self.folded
    }
}

pub fn start(
    scope: &TaskScope,
    cache_root: PathBuf,
    app_log_dir: PathBuf,
) -> LeafHandle<ActivitySnapshot> {
    start_with_watcher(
        scope,
        cache_root,
        app_log_dir,
        true,
        #[cfg(test)]
        None,
    )
}

#[cfg(test)]
type WatcherSetupGate = (
    tokio::sync::oneshot::Sender<()>,
    std::sync::mpsc::Receiver<()>,
);

fn start_with_watcher(
    scope: &TaskScope,
    cache_root: PathBuf,
    app_log_dir: PathBuf,
    native_watch: bool,
    #[cfg(test)] setup_gate: Option<WatcherSetupGate>,
) -> LeafHandle<ActivitySnapshot> {
    let manager_dir = cache_root.join("manager");
    let reports = manager_dir.join("reports.jsonl");
    let watched_log_dir = app_log_dir.clone();
    let polled_reports = reports.clone();
    let polled_logs = app_log_dir.clone();
    let read = Arc::new(Mutex::new(LogCache::default()));
    let source = start_source(
        scope,
        SourceSpec {
            name: "activity",
            domain: Domain::Activity,
            persistence: Persistence::Never("log files are the source"),
            policy: RefreshPolicy {
                debounce: Duration::from_millis(50),
                minimum_interval: Duration::from_millis(100),
            },
        },
        move |_| {
            let reports = reports.clone();
            let app_log_dir = app_log_dir.clone();
            let read = read.clone();
            async move {
                tokio::task::spawn_blocking(move || {
                    let mut cache = read.lock().unwrap_or_else(|poisoned| {
                        // A read that panicked may have left a day half updated.
                        read.clear_poison();
                        let mut cache = poisoned.into_inner();
                        *cache = LogCache::default();
                        cache
                    });
                    read_snapshot(&reports, &app_log_dir, &mut cache)
                })
                .await?
            }
        },
    );
    let observed = source.view();
    let cancellation = scope.token();
    scope.spawn(async move {
        let callback = observed.clone();
        let setup_cancel = cancellation.clone();
        let watcher = tokio::task::spawn_blocking(move || {
            if setup_cancel.is_cancelled() {
                return Ok(None);
            }
            std::fs::create_dir_all(&manager_dir)?;
            std::fs::create_dir_all(&watched_log_dir)?;
            if !native_watch {
                return Ok(None);
            }
            let mut watcher = wt_app_core::watcher::new(
                move |event: notify::Result<notify::Event>| match event {
                    Ok(event)
                        if !matches!(event.kind, notify::EventKind::Access(_))
                            && event.paths.iter().any(|path| {
                                path.file_name().is_some_and(|name| {
                                    name == "reports.jsonl"
                                        || name.to_string_lossy().starts_with("wt-native")
                                })
                            }) =>
                    {
                        callback.refresh();
                    }
                    Err(_) => {
                        callback.refresh();
                    }
                    _ => {}
                },
            )?;
            // Register canonical paths so aliases such as /tmp do not lose
            // log notifications during path matching.
            let paths = vec![
                notify::PathOp::watch_non_recursive(std::fs::canonicalize(&manager_dir)?),
                notify::PathOp::watch_non_recursive(std::fs::canonicalize(&watched_log_dir)?),
            ];
            if !setup_cancel.is_cancelled() {
                watcher.update_paths(paths)?;
            }
            #[cfg(test)]
            if let Some((entered, release)) = setup_gate {
                // Hold the native watcher before ownership returns to the
                // async source, making startup cancellation deterministic.
                let _ = entered.send(());
                release.recv_timeout(Duration::from_secs(10))?;
            }
            Ok::<_, anyhow::Error>(Some(watcher))
        })
        .await;
        let watcher = match watcher {
            Ok(Ok(watcher)) => watcher,
            error => {
                tracing::warn!(?error, "activity feeds use refresh backstop");
                None
            }
        };
        if cancellation.is_cancelled() {
            wt_app_core::watcher_cleanup::drop_watcher(watcher).await;
            return;
        }
        let fingerprint = || {
            let reports = polled_reports.clone();
            let logs = polled_logs.clone();
            let cancellation = cancellation.clone();
            tokio::task::spawn_blocking(move || feed_fingerprint(&reports, &logs, &cancellation))
        };
        let mut previous = fingerprint().await.ok();
        observed.refresh();
        let mut changed_files = tokio::time::interval(Duration::from_secs(1));
        changed_files.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        let period = Duration::from_secs(30);
        let mut backstop = tokio::time::interval_at(tokio::time::Instant::now() + period, period);
        backstop.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            tokio::select! {
                biased;
                _ = cancellation.cancelled() => break,
                _ = backstop.tick() => { observed.refresh(); },
                _ = changed_files.tick() => {
                    let current = fingerprint().await.ok();
                    if current != previous {
                        previous = current;
                        observed.refresh();
                    }
                }
            }
        }
        wt_app_core::watcher_cleanup::drop_watcher(watcher).await;
    });
    source
}

/// Bound polling to the same seven rolling logs read by the source, plus the
/// manager report file. Precise timestamps and lengths detect same-second
/// appends without hashing or repeatedly parsing unchanged log contents.
fn feed_fingerprint(
    reports: &Path,
    directory: &Path,
    cancellation: &tokio_util::sync::CancellationToken,
) -> Vec<(PathBuf, u64, Option<SystemTime>)> {
    let mut paths = std::fs::read_dir(directory)
        .into_iter()
        .flatten()
        .filter_map(Result::ok)
        .take_while(|_| !cancellation.is_cancelled())
        .map(|entry| entry.path())
        .filter(|path| {
            path.file_name().is_some_and(|name| {
                let name = name.to_string_lossy();
                name.starts_with("wt-native") && name.ends_with(".log")
            })
        })
        .collect::<Vec<_>>();
    paths.sort();
    let mut paths = paths.into_iter().rev().take(7).collect::<Vec<_>>();
    paths.push(reports.to_owned());
    paths
        .into_iter()
        .filter_map(|path| {
            let metadata = std::fs::metadata(&path).ok()?;
            Some((path, metadata.len(), metadata.modified().ok()))
        })
        .collect()
}

fn read_snapshot(
    reports: &Path,
    app_log_dir: &Path,
    cache: &mut LogCache,
) -> anyhow::Result<ActivitySnapshot> {
    let mut activity = read_app_logs(app_log_dir, cache)?;
    let batch = wt_ops::commands::manager::read_reports_from(reports, 0)?;
    for report in batch.reports.into_iter().rev().take(MAX_ATTENTION).rev() {
        let Some(at_ms) = parse_timestamp_ms(&report.at) else {
            continue;
        };
        let level = match report.level {
            wt_ops::commands::manager::ReportLevel::Info => "INFO",
            wt_ops::commands::manager::ReportLevel::Ok => "INFO",
            wt_ops::commands::manager::ReportLevel::Warn => "WARN",
            wt_ops::commands::manager::ReportLevel::Err => "ERROR",
        };
        activity.push(LogLine {
            id: None,
            at_ms,
            level: level.into(),
            channel: "attention".into(),
            source: "manager".into(),
            text: wt_core::sanitize_terminal_text(&report.text),
            event: None,
            folded: 0,
        });
    }
    activity.sort_by_key(|event| event.at_ms);
    dedupe_repeats(&mut activity);
    Ok(ActivitySnapshot {
        attention: attention_from_activity(&activity),
    })
}

/// What the feeds have read of each of the newest days' logs, kept between
/// reads so a reread after an append reads only the appended bytes.
#[derive(Default)]
struct LogCache {
    days: HashMap<PathBuf, DayLog<LogLine>>,
}

fn read_app_logs(directory: &Path, cache: &mut LogCache) -> anyhow::Result<Vec<LogLine>> {
    Ok(read_app_logs_within(directory, MAX_DAY_BYTES, cache)?.0)
}

/// The newest days' feed lines, newest day first until the window holds
/// `MAX_LINES` entries once origin fetches fold, so it shows days of
/// activity rather than a day of fetches. A day read only in part is the
/// last one read: the window never skips the part of a day it left out.
/// Also the bytes this read took from the files.
fn read_app_logs_within(
    directory: &Path,
    day_bytes: u64,
    cache: &mut LogCache,
) -> anyhow::Result<(Vec<LogLine>, u64)> {
    let entries = match std::fs::read_dir(directory) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok((Vec::new(), 0)),
        Err(error) => return Err(error.into()),
    };
    let mut paths = Vec::new();
    for entry in entries {
        let path = entry?.path();
        if path.file_name().is_some_and(|name| {
            let name = name.to_string_lossy();
            name.starts_with("wt-native") && name.ends_with(".log")
        }) {
            paths.push(path);
        }
    }
    paths.sort();
    let newest = &paths[paths.len().saturating_sub(7)..];
    cache.days.retain(|path, _| newest.contains(path));
    let mut lines: Vec<LogLine> = Vec::new();
    let mut bytes = 0;
    for path in newest.iter().rev() {
        let kept = cache.days.remove(path);
        let feed = |line: &str| {
            if might_be_feed(line) {
                parse_app_log_line(line)
            } else {
                None
            }
        };
        let (mut day, whole) = match read_day(path, day_bytes, kept, feed, &mut bytes) {
            Ok((day, whole, log)) => {
                if let Some(log) = log {
                    cache.days.insert(path.clone(), log);
                }
                (day, whole)
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(error) => return Err(error.into()),
        };
        day.sort_by_key(|event| event.at_ms);
        day.append(&mut lines);
        lines = day;
        if !whole || fold_fetches(&lines).len() >= MAX_LINES {
            break;
        }
    }
    lines.sort_by_key(|event| event.at_ms);
    let folded = fold_fetches(&lines);
    let Some(oldest) = folded.len().checked_sub(MAX_LINES) else {
        return Ok((folded, bytes));
    };
    // Fold again from the oldest entry kept, so a fold that started before
    // it counts only the fetches the window covers.
    let from_ms = folded[oldest].at_ms;
    lines.retain(|line| line.at_ms >= from_ms);
    let mut folded = fold_fetches(&lines);
    if folded.len() > MAX_LINES {
        folded.drain(..folded.len() - MAX_LINES);
    }
    Ok((folded, bytes))
}

/// Whether a raw log line can be a feed line: one that names an event, or
/// an error. Most of a day's log is neither, and is not parsed.
fn might_be_feed(line: &str) -> bool {
    line.contains("\"event_") || line.contains("\"ERROR\"") || line.contains("\"error\"")
}

/// Time-ordered lines with each origin fetch folded into the next one, so
/// a day of fetches does not fill the window. Anything else origin says keeps the fetches on
/// either side of it apart.
fn fold_fetches(lines: &[LogLine]) -> Vec<LogLine> {
    let mut folded: Vec<LogLine> = Vec::with_capacity(lines.len());
    // The latest origin line kept, and whether it is a fetch.
    let mut origin: Option<(usize, bool)> = None;
    let mut gone = Vec::with_capacity(lines.len());
    for line in lines {
        let mut line = line.clone();
        if line.source == "origin" {
            let fetch = matches!(line.feed_event(), FeedEvent::OriginFetched { .. });
            if fetch && let Some((at, true)) = origin {
                line.folded += folded[at].reports();
                gone[at] = true;
            }
            origin = Some((folded.len(), fetch));
        }
        folded.push(line);
        gone.push(false);
    }
    let mut gone = gone.into_iter();
    folded.retain(|_| !gone.next().unwrap_or(false));
    folded
}

/// Collapses burst duplicates: N processes observing one transition each
/// log it, and a repeated failing key logs the same error each press.
fn dedupe_repeats(events: &mut Vec<LogLine>) {
    let mut previous = HashMap::<(String, String, String), u64>::new();
    events.retain(|event| {
        let key = (
            event.channel.clone(),
            event.source.clone(),
            event.text.clone(),
        );
        if previous
            .get(&key)
            .is_some_and(|at_ms| event.at_ms.saturating_sub(*at_ms) <= REPEAT_WINDOW_MS)
        {
            false
        } else {
            previous.insert(key, event.at_ms);
            true
        }
    });
}

/// What has been read of one day's log: the lines `keep` took from its
/// complete lines from `from` up to `read`, each with the offset it begins at.
struct DayLog<T> {
    /// Device and inode: a log replaced under the same name is another file.
    file: (u64, u64),
    from: u64,
    read: u64,
    /// The bytes just before `read`, compared before reusing the rest, so a
    /// log truncated and written past `read` again is read afresh. Bytes
    /// before the seam are taken as unchanged: wt's logger only appends.
    seam: Vec<u8>,
    lines: Vec<(u64, T)>,
}

const SEAM_BYTES: u64 = 64;

/// What `keep` takes from each line of the last `limit` bytes of a file from
/// its first whole line, whether that is the whole file, and what to keep for
/// the next read. A `kept` read of the same file is reused and only the bytes
/// appended since are read, so the lines are the ones a read from scratch
/// gives. Lines are read one at a time: a day's log is megabytes, and a
/// buffer that size stays in the process's footprint after it is freed.
fn read_day<T: Clone>(
    path: &Path,
    limit: u64,
    kept: Option<DayLog<T>>,
    mut keep: impl FnMut(&str) -> Option<T>,
    bytes: &mut u64,
) -> std::io::Result<(Vec<T>, bool, Option<DayLog<T>>)> {
    let mut file = File::open(path)?;
    let metadata = file.metadata()?;
    let length = metadata.len();
    let identity = (metadata.dev(), metadata.ino());
    let start = length.saturating_sub(limit);
    let kept = kept.filter(|day| {
        day.file == identity
            && day.from <= start
            && start <= day.read
            && day.read <= length
            && seam_holds(&file, day, bytes)
    });
    let (mut day, mut at) = match kept {
        Some(mut day) => {
            day.lines.retain(|(at, _)| *at >= start);
            // Lines before `start` are gone: a window that later starts
            // earlier (the file was cut back) must read afresh.
            day.from = start;
            let at = day.read;
            (day, at)
        }
        None => {
            let mut at = start.saturating_sub(1);
            file.seek(SeekFrom::Start(at))?;
            let fresh = DayLog {
                file: identity,
                from: start,
                read: start,
                seam: Vec::new(),
                lines: Vec::new(),
            };
            if start == 0 {
                (fresh, 0)
            } else {
                let mut reader = BufReader::new(&mut file);
                let mut previous = [0];
                at += reader.read(&mut previous)? as u64;
                if at < start {
                    // Shorter than it was a moment ago: nothing to read.
                    return Ok((Vec::new(), false, None));
                }
                if previous[0] != b'\n' {
                    let mut partial = Vec::new();
                    at += reader.read_until(b'\n', &mut partial)? as u64;
                    *bytes += partial.len() as u64;
                    if partial.last() != Some(&b'\n') {
                        // No whole line begins in the window yet.
                        return Ok((Vec::new(), false, None));
                    }
                }
                *bytes += 1;
                (DayLog { read: at, ..fresh }, at)
            }
        }
    };
    file.seek(SeekFrom::Start(at))?;
    let mut reader = BufReader::new(&file);
    let mut line = Vec::new();
    let mut unfinished = None;
    let read_before = day.read;
    loop {
        line.clear();
        let count = reader.read_until(b'\n', &mut line)? as u64;
        if count == 0 {
            break;
        }
        *bytes += count;
        let begins = at;
        at += count;
        let text = String::from_utf8_lossy(&line);
        let text = text.strip_suffix('\n').unwrap_or(&text);
        let taken = keep(text.strip_suffix('\r').unwrap_or(text));
        if line.last() == Some(&b'\n') {
            day.lines.extend(taken.map(|taken| (begins, taken)));
            day.read = at;
        } else {
            // Still being written: shown as a read from scratch shows it,
            // and read again once it ends.
            unfinished = taken;
        }
    }
    if day.read != read_before || day.seam.is_empty() {
        let seam_from = day.read.saturating_sub(SEAM_BYTES);
        day.seam = vec![0; (day.read - seam_from) as usize];
        file.read_exact_at(&mut day.seam, seam_from)?;
        *bytes += day.seam.len() as u64;
    }
    let lines = day
        .lines
        .iter()
        .map(|(_, line)| line.clone())
        .chain(unfinished)
        .collect();
    Ok((lines, start == 0, Some(day)))
}

fn seam_holds<T>(file: &File, day: &DayLog<T>, bytes: &mut u64) -> bool {
    let mut now = vec![0; day.seam.len()];
    *bytes += now.len() as u64;
    file.read_exact_at(&mut now, day.read - day.seam.len() as u64)
        .is_ok_and(|()| now == day.seam)
}

/// Parses one native log record into a feed line. The feeds show only
/// user-facing events, like the TypeScript `EVENT`/`ATTN` log tags:
/// explicit `event_*` records, plus errors raised by wt itself. Plain
/// INFO/WARN records (input latency, terminal lifecycle, scheduler
/// telemetry) stay in the file for diagnosis and never reach the panes.
fn parse_app_log_line(line: &str) -> Option<LogLine> {
    let value: Value = serde_json::from_str(line).ok()?;
    let fields = value.get("fields")?;
    let level = value.get("level")?.as_str()?.to_ascii_uppercase();
    let timestamp = value.get("timestamp")?.as_str()?;
    let at_ms = fields
        .get("event_at_ms")
        .and_then(Value::as_u64)
        .or_else(|| parse_timestamp_ms(timestamp))?;
    // An explicit event names its text, or marks itself with a channel and
    // carries the text as its message (plus any error field).
    let event_text = match fields.get("event_text").and_then(Value::as_str) {
        Some(text) => Some(text.to_owned()),
        None if fields.get("event_channel").is_some() => plain_error_text(fields),
        None => None,
    };
    let (source, text, channel) = match event_text {
        Some(text) => (
            fields
                .get("event_source")
                .and_then(Value::as_str)
                .filter(|source| !source.trim().is_empty())
                .unwrap_or("wt")
                .to_owned(),
            text,
            fields
                .get("event_channel")
                .and_then(Value::as_str)
                .unwrap_or("activity")
                .to_owned(),
        ),
        None => {
            let target = value.get("target").and_then(Value::as_str).unwrap_or("");
            // Warnings reach the feeds only when marked as events, since
            // most describe plumbing; wt's own errors always do.
            if level != "ERROR" || !is_user_facing_error_target(target) {
                return None;
            }
            (
                "wt".to_owned(),
                plain_error_text(fields)?,
                "activity".to_owned(),
            )
        }
    };
    // A structured producer logs its event beside the text; the text is
    // derived from it, so the two never disagree.
    let event = fields
        .get("event_data")
        .and_then(Value::as_str)
        .and_then(|data| serde_json::from_str::<wt_core::feed::FeedEvent>(data).ok())
        .map(wt_core::feed::FeedEvent::sanitized);
    // A line logged by v0.2.8 carries a numeric `event_number`, which names
    // nothing now and is left out.
    let id = fields
        .get("event_id")
        .and_then(Value::as_str)
        .and_then(wt_core::WorktreeId::parse);
    Some(LogLine {
        at_ms,
        level,
        channel,
        id,
        source: wt_core::sanitize_terminal_text(&source),
        text: wt_core::sanitize_terminal_text(&text),
        event,
        folded: 0,
    })
}

/// wt's own errors reach the feeds; terminal-driver and dependency
/// records are diagnostics for the log file only. `wt` is the library crate
/// of wt-cli and the explicit targets (`wt::removal`, `wt::origin`) that any
/// crate logs under.
fn is_user_facing_error_target(target: &str) -> bool {
    let crate_name = target.split("::").next().unwrap_or("");
    (crate_name == "wt" || crate_name.starts_with("wt_")) && !target.starts_with("wt_tui::terminal")
}

/// A logged failure names its cause in the `error` field; the feed shows
/// it, since "action failed" alone tells the reader nothing. The
/// controller's "TUI action failed" wording names an internal layer, so
/// the feed reads like the TypeScript `<verb> failed: <cause>` lines.
fn plain_error_text(fields: &Value) -> Option<String> {
    let message = fields.get("message").and_then(Value::as_str)?;
    let message = match message {
        "TUI action failed" => "action failed",
        message => message,
    };
    Some(match fields.get("error").and_then(Value::as_str) {
        Some(error) => format!("{message}: {error}"),
        None => message.to_owned(),
    })
}

/// The channel of an event that takes earlier attention lines off the feed:
/// those from its source whose text starts with its text, once what they
/// reported is over (a failed pane running again).
pub(crate) const RESOLVED_CHANNEL: &str = "resolved";

fn attention_from_activity(activity: &[LogLine]) -> Vec<AttentionLine> {
    let mut attention = Vec::<AttentionLine>::new();
    for event in activity {
        if event.channel == RESOLVED_CHANNEL {
            attention.retain(|line| {
                !(line.source == event.source && line.text.starts_with(&event.text))
            });
        } else if event.channel == "attention" || event.level == "ERROR" {
            // Lines logged before the pane's policy, or by an older build,
            // keep to it too.
            let feed = event.feed_event();
            if feed.wants_attention() {
                attention.push(AttentionLine {
                    at_ms: event.at_ms,
                    source: event.source.clone(),
                    id: event.id,
                    text: event.text.clone(),
                    event: feed,
                });
            }
        }
    }
    collapse_repeats(&mut attention);
    if attention.len() > MAX_ATTENTION {
        attention.drain(..attention.len() - MAX_ATTENTION);
    }
    attention
}

fn parse_timestamp_ms(timestamp: &str) -> Option<u64> {
    let parsed = OffsetDateTime::parse(timestamp, &Rfc3339).ok()?;
    u64::try_from(parsed.unix_timestamp_nanos() / 1_000_000).ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use wt_app_core::feeds::{append_attention_at, bound_feeds, epoch_ms};

    #[tokio::test]
    async fn native_watchers_drain_when_cancelled_during_startup() {
        let mut hosts = tokio::task::JoinSet::new();
        for _ in 0..4 {
            hosts.spawn(async {
                let root = tempfile::tempdir().unwrap();
                let scope = TaskScope::new();
                let (entered, started) = tokio::sync::oneshot::channel();
                let (release, held) = std::sync::mpsc::channel();
                let _source = start_with_watcher(
                    &scope,
                    root.path().join("cache"),
                    root.path().join("logs"),
                    true,
                    Some((entered, held)),
                );
                // This only bounds a broken test harness. The behavioral
                // deadline starts below, after native setup is held in flight.
                tokio::time::timeout(Duration::from_secs(10), started)
                    .await
                    .unwrap()
                    .unwrap();
                scope.cancel();
                release.send(()).unwrap();
                scope.shutdown(Duration::from_secs(5)).await.unwrap();
            });
        }
        while let Some(result) = hosts.join_next().await {
            result.unwrap();
        }
    }

    #[tokio::test]
    async fn log_append_refreshes_without_native_notifications() {
        let root = tempfile::tempdir().unwrap();
        let logs = root.path().join("logs");
        std::fs::create_dir_all(&logs).unwrap();
        let log = logs.join("wt-native.fixture.log");
        std::fs::write(&log, "").unwrap();
        let scope = TaskScope::new();
        let source = start_with_watcher(&scope, root.path().join("cache"), logs, false, None);
        let mut updates = source.subscribe();
        tokio::time::timeout(
            Duration::from_secs(2),
            updates.wait_for(|snapshot| snapshot.data().is_some()),
        )
        .await
        .unwrap()
        .unwrap();
        // The append can occur in the same timestamp second as creation.
        std::fs::write(&log, concat!(r#"{"timestamp":"2026-10-09T12:00:00Z","level":"INFO","fields":{"event_at_ms":10,"event_channel":"attention","event_source":"fixture","event_text":"live append"},"target":"wt_attention"}"#, "\n")).unwrap();
        tokio::time::timeout(
            Duration::from_secs(3),
            updates.wait_for(|snapshot| {
                snapshot.data().is_some_and(|data| {
                    data.attention.iter().any(|line| line.text == "live append")
                })
            }),
        )
        .await
        .unwrap()
        .unwrap();
        scope.shutdown(Duration::from_secs(1)).await.unwrap();
    }

    #[test]
    fn a_logged_error_field_follows_the_message() {
        let line = r#"{"timestamp":"2026-10-09T12:00:00Z","level":"ERROR","fields":{"message":"TUI action failed","error":"no such worktree"},"target":"wt::controller"}"#;
        let event = parse_app_log_line(line).unwrap();
        assert_eq!(event.text, "action failed: no such worktree");
        assert_eq!(event.source, "wt");
    }

    #[test]
    fn internal_telemetry_never_reaches_the_feeds() {
        for line in [
            r#"{"timestamp":"2026-10-09T12:00:00Z","level":"INFO","fields":{"message":"input latency","ms":12},"target":"wt_tui::terminal"}"#,
            r#"{"timestamp":"2026-10-09T12:00:00Z","level":"INFO","fields":{"message":"terminal stopped"},"target":"wt_tui::terminal::driver"}"#,
            r#"{"timestamp":"2026-10-09T12:00:00Z","level":"ERROR","fields":{"message":"terminal stopped","error":"eof"},"target":"wt_tui::terminal"}"#,
            r#"{"timestamp":"2026-10-09T12:00:00Z","level":"WARN","fields":{"message":"activity feeds use refresh backstop"},"target":"wt::activity_source"}"#,
            r#"{"timestamp":"2026-10-09T12:00:00Z","level":"ERROR","fields":{"message":"connection reset"},"target":"hyper::proto"}"#,
            r#"{"timestamp":"2026-10-09T12:00:00Z","level":"WARN","fields":{"message":"filesystem watcher unavailable; using refresh backstop"},"target":"wt::freshness"}"#,
            r#"{"timestamp":"2026-10-09T12:00:00Z","level":"WARN","fields":{"message":"removed-worktree history refresh failed"},"target":"wt::history_source"}"#,
        ] {
            assert_eq!(parse_app_log_line(line), None, "{line}");
        }
    }

    #[test]
    fn a_background_failure_warning_is_read_as_a_feed_line() {
        let line = r#"{"timestamp":"2026-10-09T12:00:00Z","level":"WARN","fields":{"message":"background merge-when-ready retry failed","error":"HTTP 502","event_channel":"activity"},"target":"wt::github_actions"}"#;
        let event = parse_app_log_line(line).unwrap();
        assert_eq!(
            event.text,
            "background merge-when-ready retry failed: HTTP 502"
        );
        assert_eq!(event.channel, "activity");
    }

    #[test]
    fn structured_events_never_show_a_module_path_source() {
        let line = r#"{"timestamp":"2026-10-09T12:00:00Z","level":"INFO","fields":{"event_text":"fetched git origin (87ms)"},"target":"wt::origin"}"#;
        let event = parse_app_log_line(line).unwrap();
        assert_eq!(event.source, "wt");
        assert_eq!(event.text, "fetched git origin (87ms)");
    }

    #[test]
    fn a_resolved_failure_leaves_the_attention_feed() {
        let line = |at_ms, channel: &str, source: &str, text: &str| LogLine {
            id: None,
            at_ms,
            level: "WARN".into(),
            channel: channel.into(),
            source: source.into(),
            text: text.into(),
            event: None,
            folded: 0,
        };
        let attention = attention_from_activity(&[
            line(
                1,
                "attention",
                "bravo",
                "Terminal command failed. F12 starts it again.",
            ),
            line(
                2,
                "attention",
                "echo",
                "Terminal command failed. F12 starts it again.",
            ),
            line(3, RESOLVED_CHANNEL, "bravo", "Terminal command failed."),
            line(4, "attention", "bravo", "something else"),
        ]);
        assert_eq!(
            attention
                .iter()
                .map(|line| (line.source.as_str(), line.at_ms))
                .collect::<Vec<_>>(),
            [("echo", 2), ("bravo", 4)]
        );
    }

    #[test]
    fn one_event_reported_twice_is_one_line_and_a_later_repeat_stays() {
        let line = |at_ms, text: &str| LogLine {
            id: None,
            at_ms,
            level: "ERROR".into(),
            channel: "activity".into(),
            source: "wt".into(),
            text: text.into(),
            event: None,
            folded: 0,
        };
        let attention = attention_from_activity(&[
            line(1_000, "action failed: offline"),
            line(3_000, "action failed: offline"),
            line(60_000, "action failed: offline"),
            line(61_000, "feature: ready"),
        ]);
        // The pane folds the later repeat into one row with a count.
        assert_eq!(
            attention.iter().map(|line| line.at_ms).collect::<Vec<_>>(),
            [3_000, 60_000, 61_000],
        );
        let mut board = wt_board::Board::default();
        append_attention_at(&mut board, epoch_ms(), "wt", "same");
        board.attention.push(AttentionLine::from_text(
            board.attention[0].at_ms + 1_000,
            "wt",
            "ERROR",
            "same",
        ));
        bound_feeds(&mut board);
        assert_eq!(board.attention.len(), 1);
    }

    #[test]
    fn a_line_logged_with_its_event_reads_back_as_that_event_and_progress_stays_off_attention() {
        let event = wt_core::feed::FeedEvent::Status {
            state: wt_core::WorkState::Ready,
            risk: Some(wt_core::WorkRisk::Low),
            blocked_on: None,
            checks: vec![],
            note: Some("a note - with a dash [and brackets]".into()),
        };
        let record = |channel: &str, text: &str, data: Option<String>| {
            let mut fields = serde_json::json!({
                "event_at_ms": 10,
                "event_channel": channel,
                "event_source": "one",
                "event_text": text,
            });
            if let Some(data) = data {
                fields["event_data"] = data.into();
                fields["event_id"] = "B4".into();
            }
            serde_json::json!({"timestamp":"2026-10-09T12:00:00Z","level":"INFO","fields":fields,"target":"wt_attention"}).to_string()
        };
        let parsed = parse_app_log_line(&record(
            "attention",
            &event.text(),
            Some(serde_json::to_string(&event).unwrap()),
        ))
        .unwrap();
        assert_eq!(parsed.event.as_ref(), Some(&event));
        // The worktree's ID rides with the line, so it outlives the row.
        assert_eq!(parsed.id, wt_core::WorktreeId::parse("B4"));
        // An older build logged progress on the attention channel; the feed
        // keeps to today's policy.
        let working = parse_app_log_line(&record("attention", "→ working", None)).unwrap();
        let attention = attention_from_activity(&[parsed, working]);
        assert_eq!(attention.len(), 1);
        assert_eq!(attention[0].event, event);
        assert_eq!(attention[0].id, wt_core::WorktreeId::parse("B4"));
    }

    #[test]
    fn parses_structured_native_log_fields_and_error_attention() {
        let line = r#"{"timestamp":"2026-10-09T12:00:00Z","level":"INFO","fields":{"event_at_ms":10,"event_channel":"attention","event_source":"slug","event_text":"ready"},"target":"wt_attention"}"#;
        let parsed = parse_app_log_line(line).unwrap();
        assert_eq!(parsed.at_ms, 10);
        assert_eq!(parsed.source, "slug");
        assert_eq!(parsed.channel, "attention");
        let mut error = parsed.clone();
        error.level = "ERROR".into();
        error.channel = "activity".into();
        assert_eq!(attention_from_activity(&[error]).len(), 1);
    }

    #[test]
    fn bounded_feed_keeps_independent_attention_tail() {
        let activity = (0..MAX_LINES + 10)
            .map(|at_ms| LogLine {
                id: None,
                at_ms: at_ms as u64,
                level: if at_ms % 2 == 0 { "ERROR" } else { "INFO" }.into(),
                channel: "activity".into(),
                source: "test".into(),
                text: at_ms.to_string(),
                event: None,
                folded: 0,
            })
            .collect::<Vec<_>>();
        assert_eq!(activity.len(), MAX_LINES + 10);
        assert_eq!(attention_from_activity(&activity).len(), MAX_ATTENTION);
    }

    #[test]
    fn duplicate_attention_from_multiple_processes_collapses_only_nearby_lines() {
        let line = |at_ms| LogLine {
            id: None,
            at_ms,
            level: "INFO".into(),
            channel: "attention".into(),
            source: "wt".into(),
            text: "feature: ready".into(),
            event: None,
            folded: 0,
        };
        let mut events = vec![line(1_000), line(4_000), line(8_000)];
        dedupe_repeats(&mut events);
        assert_eq!(
            events.iter().map(|event| event.at_ms).collect::<Vec<_>>(),
            [1_000, 8_000]
        );
    }

    /// A log record as a producer writes one.
    fn record(at_ms: u64, source: &str, level: &str, text: &str) -> String {
        serde_json::json!({
            "timestamp": "2026-12-09T12:00:00Z",
            "level": level,
            "fields": {"event_at_ms": at_ms, "event_source": source, "event_text": text},
            "target": "wt_attention",
        })
        .to_string()
    }

    fn fetch(at_ms: u64) -> String {
        record(
            at_ms,
            "origin",
            "INFO",
            "fetched git origin (90ms, backstop)",
        )
    }

    /// Fetches fold before the window is cut, so it holds the entries
    /// that are not fetches, across days; a fold the cut runs through
    /// counts only the fetches inside the window, at the latest one's time.
    #[test]
    fn the_window_holds_activity_and_fetches_fold_inside_it() {
        let directory = tempfile::tempdir().unwrap();
        let mut at_ms = 0;
        for day in ["wt-native.2026-12-08.log", "wt-native.2026-12-09.log"] {
            let mut log = String::new();
            for n in 0..400 {
                at_ms += 1_000;
                log.push_str(&fetch(at_ms));
                log.push('\n');
                // Plumbing the feeds never show sits between the records.
                log.push_str(r#"{"timestamp":"2026-12-09T12:00:00Z","level":"INFO","fields":{"message":"input latency"},"target":"wt_tui::terminal"}"#);
                log.push('\n');
                at_ms += 1_000;
                log.push_str(&record(at_ms, "one", "INFO", &format!("line {n}")));
                log.push('\n');
            }
            at_ms += 1_000;
            log.push_str(&fetch(at_ms));
            log.push('\n');
            std::fs::write(directory.path().join(day), log).unwrap();
        }
        let lines = read_app_logs(directory.path(), &mut LogCache::default()).unwrap();
        assert_eq!(lines.len(), MAX_LINES);
        let fetches: Vec<_> = lines
            .iter()
            .filter(|line| line.source == "origin")
            .collect();
        assert_eq!(fetches.len(), 1);
        // 499 lines of the 800 are kept; the fetches from the first kept
        // one on are 499 between them and one after the last.
        assert_eq!(lines[0].text, "line 301");
        assert_eq!(fetches[0].reports(), 500);
        assert_eq!(fetches[0].at_ms, at_ms);
        assert_eq!(lines.last().unwrap().at_ms, at_ms);
    }

    /// A failure from origin keeps the fetches either side of it apart,
    /// and a day read only in part is the oldest one read.
    #[test]
    fn a_failure_breaks_the_fold_and_a_day_read_in_part_ends_the_history() {
        let directory = tempfile::tempdir().unwrap();
        let older = [record(1, "one", "INFO", "moved to the inbox")].join("\n");
        let newer = [
            fetch(10),
            record(11, "one", "INFO", "moved to Web"),
            fetch(12),
            record(13, "origin", "WARN", "git origin fetch is failing: offline"),
            fetch(14),
            fetch(15),
        ]
        .join("\n");
        std::fs::write(directory.path().join("wt-native.2026-12-08.log"), &older).unwrap();
        std::fs::write(directory.path().join("wt-native.2026-12-09.log"), &newer).unwrap();
        let shown = |lines: Vec<LogLine>| {
            lines
                .iter()
                .map(|line| (line.at_ms, line.reports()))
                .collect::<Vec<_>>()
        };
        assert_eq!(
            shown(read_app_logs(directory.path(), &mut LogCache::default()).unwrap()),
            [(1, 1), (11, 1), (12, 2), (13, 1), (15, 2)]
        );
        // Cut inside the newer day: the older one is not read.
        let cut = newer.len() as u64 - 10;
        assert_eq!(
            shown(
                read_app_logs_within(directory.path(), cut, &mut LogCache::default())
                    .unwrap()
                    .0
            ),
            [(11, 1), (12, 1), (13, 1), (15, 2)]
        );
    }

    #[test]
    fn tail_cutoff_inside_unicode_scalar_skips_partial_record() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("wt-native.log");
        std::fs::write(&path, "12345678🙂discard\nretained\n").unwrap();
        let length = std::fs::metadata(&path).unwrap().len();
        let (lines, whole) = raw(&path, length - 9);
        assert_eq!(lines, ["retained"]);
        assert!(!whole);
    }

    /// A cut on a line boundary keeps that line; lines read as `str::lines`
    /// splits them, a last line without its newline included.
    #[test]
    fn tail_cut_on_a_line_boundary_keeps_the_line() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("wt-native.log");
        std::fs::write(&path, "first\nsecond\r\nthird").unwrap();
        let read = |limit| raw(&path, limit);
        assert_eq!(
            read(13),
            (vec!["second".to_owned(), "third".to_owned()], false)
        );
        assert_eq!(
            read(64),
            (
                vec!["first".to_owned(), "second".to_owned(), "third".to_owned()],
                true
            )
        );
    }

    /// Every line of the last `limit` bytes, read from scratch.
    fn raw(path: &Path, limit: u64) -> (Vec<String>, bool) {
        let (lines, whole, _) =
            read_day(path, limit, None, |line| Some(line.to_owned()), &mut 0).unwrap();
        (lines, whole)
    }

    fn append(path: &Path, text: &str) {
        use std::io::Write;
        let mut file = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(path)
            .unwrap();
        file.write_all(text.as_bytes()).unwrap();
    }

    /// A reread after an append reads the appended bytes and a little
    /// before them, not the day again.
    #[test]
    fn an_append_is_all_a_reread_reads() {
        let directory = tempfile::tempdir().unwrap();
        let day = directory.path().join("wt-native.2026-12-09.log");
        for n in 0..200 {
            append(
                &day,
                &format!("{}\n", record(n, "one", "INFO", &format!("line {n}"))),
            );
        }
        let mut cache = LogCache::default();
        let (lines, first) =
            read_app_logs_within(directory.path(), MAX_DAY_BYTES, &mut cache).unwrap();
        assert_eq!(lines.len(), 200);
        let added = format!("{}\n", record(500, "one", "INFO", "appended"));
        append(&day, &added);
        let (lines, again) =
            read_app_logs_within(directory.path(), MAX_DAY_BYTES, &mut cache).unwrap();
        assert_eq!(lines.last().unwrap().text, "appended");
        assert!(first > 200 * 50, "{first}");
        assert!(again <= added.len() as u64 + 2 * SEAM_BYTES, "{again}");
    }

    /// A log truncated, replaced under its name, or joined by a new day is
    /// read again, and reads as it would from scratch.
    #[test]
    fn a_truncated_replaced_or_rotated_log_is_read_again() {
        let directory = tempfile::tempdir().unwrap();
        let day = directory.path().join("wt-native.2026-12-09.log");
        let line = |n: u64, text: &str| format!("{}\n", record(n, "one", "INFO", text));
        append(&day, &(line(1, "first") + &line(2, "second")));
        let mut cache = LogCache::default();
        let mut read = || {
            let (cached, _) =
                read_app_logs_within(directory.path(), MAX_DAY_BYTES, &mut cache).unwrap();
            let fresh = read_app_logs(directory.path(), &mut LogCache::default()).unwrap();
            assert_eq!(cached, fresh);
            cached.into_iter().map(|line| line.text).collect::<Vec<_>>()
        };
        assert_eq!(read(), ["first", "second"]);
        // Truncated and written past where the last read stopped.
        std::fs::OpenOptions::new()
            .write(true)
            .truncate(true)
            .open(&day)
            .unwrap();
        append(
            &day,
            &(line(3, "rewritten") + &line(4, "and longer than before, by a fair margin")),
        );
        assert_eq!(
            read(),
            ["rewritten", "and longer than before, by a fair margin"]
        );
        let replacement = directory.path().join("replacement");
        std::fs::write(
            &replacement,
            line(5, "replaced") + &line(6, "under the same name, longer still"),
        )
        .unwrap();
        std::fs::rename(&replacement, &day).unwrap();
        assert_eq!(read(), ["replaced", "under the same name, longer still"]);
        append(
            &directory.path().join("wt-native.2026-12-10.log"),
            &line(7, "next day"),
        );
        assert_eq!(
            read(),
            ["replaced", "under the same name, longer still", "next day"]
        );
    }

    /// Whatever happens to the logs between reads, a read that keeps what
    /// it read before shows what a read from scratch shows.
    #[test]
    fn a_kept_read_equals_a_read_from_scratch() {
        for seed in 1..=6u64 {
            let directory = tempfile::tempdir().unwrap();
            let mut state = seed.wrapping_mul(0x9E37_79B9_7F4A_7C15);
            let mut next = |bound: u64| {
                state ^= state << 13;
                state ^= state >> 7;
                state ^= state << 17;
                state % bound
            };
            // Small windows move the start of each day's read as it grows.
            let limit = [600, 4_000, MAX_DAY_BYTES][seed as usize % 3];
            let mut cache = LogCache::default();
            let mut days = 1u64;
            let mut at_ms = 0;
            let mut unfinished = String::new();
            for step in 0..400 {
                let today = directory
                    .path()
                    .join(format!("wt-native.2026-12-{days:02}.log"));
                match next(20) {
                    0 => {
                        days += 1;
                        unfinished.clear();
                    }
                    1 => {
                        let keep = std::fs::metadata(&today).map_or(0, |m| next(m.len() + 1));
                        let file = std::fs::OpenOptions::new()
                            .create(true)
                            .truncate(false)
                            .write(true)
                            .open(&today)
                            .unwrap();
                        file.set_len(keep).unwrap();
                        unfinished.clear();
                    }
                    2 => {
                        let replacement = directory.path().join("replacement");
                        std::fs::write(&replacement, fetch(at_ms) + "\n").unwrap();
                        std::fs::rename(&replacement, &today).unwrap();
                        unfinished.clear();
                    }
                    3 if days > 8 => {
                        let oldest = directory
                            .path()
                            .join(format!("wt-native.2026-12-{:02}.log", days - 8));
                        let _ = std::fs::remove_file(oldest);
                    }
                    _ => {
                        let mut text = std::mem::take(&mut unfinished);
                        for _ in 0..next(40) {
                            at_ms += 1 + next(3_000);
                            text += &match next(6) {
                                0 => fetch(at_ms),
                                1 => record(at_ms, "origin", "WARN", "git origin fetch is failing: offline"),
                                2 => r#"{"timestamp":"2026-12-09T12:00:00Z","level":"INFO","fields":{"message":"input latency"},"target":"wt_tui::terminal"}"#.to_owned(),
                                3 => record(at_ms, "one", "INFO", &format!("é {step} {}", next(5))),
                                _ => record(at_ms, "one", "INFO", &format!("line {step}")),
                            };
                            text += if next(5) == 0 { "\r\n" } else { "\n" };
                        }
                        // Part of a line, finished by a later append.
                        if next(4) == 0 {
                            let line = record(at_ms + 1, "one", "INFO", "split") + "\n";
                            let cut = next(line.len() as u64) as usize;
                            text += &line[..cut];
                            unfinished = line[cut..].to_owned();
                        }
                        append(&today, &text);
                    }
                }
                let (cached, _) =
                    read_app_logs_within(directory.path(), limit, &mut cache).unwrap();
                let (fresh, _) =
                    read_app_logs_within(directory.path(), limit, &mut LogCache::default())
                        .unwrap();
                assert_eq!(cached, fresh, "seed {seed}, step {step}");
            }
        }
    }

    /// Windows smaller than a record and cuts that stay at or above where the
    /// last read stopped: a kept read of one day's short lines still shows
    /// what a read from scratch shows.
    #[test]
    fn a_kept_read_of_small_windows_equals_a_read_from_scratch() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("wt-native.2026-12-09.log");
        let read = |limit, kept| read_day(&path, limit, kept, |line| Some(line.to_owned()), &mut 0);
        for seed in 1..=40u64 {
            std::fs::write(&path, "").unwrap();
            let mut state = seed.wrapping_mul(0x9E37_79B9_7F4A_7C15);
            let mut next = |bound: u64| {
                state ^= state << 13;
                state ^= state >> 7;
                state ^= state << 17;
                state % bound
            };
            let limit = 1 + next(120);
            let mut kept: Option<DayLog<String>> = None;
            for step in 0..150 {
                let length = std::fs::metadata(&path).unwrap().len();
                match next(6) {
                    0 => {
                        let read = kept.as_ref().map_or(0, |day| day.read).min(length);
                        // Half the cuts stay at or above the read point.
                        let cut = if next(2) == 0 {
                            read + next(length - read + 1)
                        } else {
                            next(length + 1)
                        };
                        std::fs::OpenOptions::new()
                            .write(true)
                            .open(&path)
                            .unwrap()
                            .set_len(cut)
                            .unwrap();
                    }
                    _ => {
                        let mut text = String::new();
                        for _ in 0..next(6) {
                            text += &format!("{step}-{}", next(1_000));
                            text += if next(4) == 0 { "\r\n" } else { "\n" };
                        }
                        if next(3) == 0 {
                            text += "unfinished";
                        }
                        append(&path, &text);
                    }
                }
                let (cached, cached_whole, day) = read(limit, kept.take()).unwrap();
                let (fresh, fresh_whole, _) = read(limit, None).unwrap();
                assert_eq!(
                    (cached, cached_whole),
                    (fresh, fresh_whole),
                    "seed {seed}, step {step}, window {limit}"
                );
                kept = day;
            }
        }
    }
}
