//! Prepares controller-local clock labels for timestamps shown by the TUI.

use std::{
    collections::{BTreeMap, BTreeSet},
    sync::Arc,
};

use wt_board::Board;
use wt_runtime::{SourceHandle, TaskScope, derived_channel};

const MAX_LABELLED_TIMESTAMPS: usize = 1_024;
/// Row history timestamps labelled per board; the newest win past this.
const MAX_HISTORY_TIMESTAMPS: usize = 16_384;
/// "today" and "yesterday" are rechecked this often, so labels prepared
/// before the day turns do not outlive it.
const DAY_CHECK: std::time::Duration = std::time::Duration::from_secs(60);

/// Adds local clock labels to the current board snapshot without doing timezone
/// work on the terminal input or render thread.
pub fn overlay(scope: &TaskScope, board: SourceHandle<Board>) -> SourceHandle<Board> {
    let (output, mut publisher) = derived_channel(scope, "display-time");
    let cancellation = scope.token();
    scope.spawn(async move {
        let mut updates = board.subscribe();
        updates.mark_changed();
        let mut cache = BTreeMap::<u64, String>::new();
        let mut history = BTreeMap::<u64, wt_board::LocalStamp>::new();
        let mut history_day = None::<(i64, tokio::time::Instant)>;
        loop {
            tokio::select! {
                biased;
                _ = cancellation.cancelled() => break,
                request = publisher.requested() => {
                    if request.is_none() { break; }
                    board.forward(&publisher.take_demand());
                    updates.mark_changed();
                }
                changed = updates.changed() => {
                    if changed.is_err() { break; }
                    updates.borrow_and_update();
                }
            }

            let base = updates.borrow().clone();
            let Some(data) = base.data().map(Arc::as_ref) else {
                publisher.publish(base);
                continue;
            };

            let timestamps = visible_timestamps(data);
            cache.retain(|timestamp, _| timestamps.contains(timestamp));
            let missing: Vec<_> = timestamps
                .iter()
                .filter(|timestamp| !cache.contains_key(timestamp))
                .copied()
                .collect();
            if !missing.is_empty() {
                let converted = tokio::task::spawn_blocking(move || local_time_labels(missing))
                    .await
                    .unwrap_or_else(|error| {
                        tracing::warn!(%error, "prepare local display timestamps");
                        BTreeMap::new()
                    });
                cache.extend(converted);
            }

            let wanted = history_timestamps(data);
            history.retain(|timestamp, _| wanted.contains(timestamp));
            let day_checked = history_day.is_some_and(|(_, at)| at.elapsed() < DAY_CHECK);
            if !wanted.is_empty() && (!day_checked || wanted.len() != history.len()) {
                let known_day = history_day.map(|(day, _)| day);
                let missing: Vec<_> = wanted
                    .iter()
                    .filter(|timestamp| !history.contains_key(timestamp))
                    .copied()
                    .collect();
                let all: Vec<_> = wanted.iter().copied().collect();
                let now_ms = crate::feeds::epoch_ms();
                let prepared = tokio::task::spawn_blocking(move || {
                    let today = local_day(now_ms)?;
                    // Every label names its day relative to today.
                    let stale = known_day != Some(today);
                    let stamps = history_stamps(if stale { all } else { missing }, today);
                    Some((today, stale, stamps))
                })
                .await
                .ok()
                .flatten();
                if let Some((today, stale, stamps)) = prepared {
                    if stale {
                        history.clear();
                    }
                    history.extend(stamps);
                    history_day = Some((today, tokio::time::Instant::now()));
                }
            }

            let mut projected = data.clone();
            projected.local_times.clone_from(&cache);
            projected.history_times.clone_from(&history);
            // Labels add no observation of their own: the board's state,
            // domains and observation stamps pass through unchanged, which
            // replaces the old pass-through of `updated_at`.
            publisher.publish(base.derive(Some(Arc::new(projected))));
        }
    });
    output
}

fn visible_timestamps(board: &Board) -> BTreeSet<u64> {
    let mut timestamps: BTreeSet<_> = board
        .attention
        .iter()
        .rev()
        .take(MAX_LABELLED_TIMESTAMPS)
        .map(|line| line.at_ms)
        .chain((board.attention_seen_ms != 0).then_some(board.attention_seen_ms))
        .filter(|timestamp| *timestamp > 0)
        .collect();

    // Preserve every visible attention timestamp and the watermark first.
    // If an unusually large attention feed exceeds the cap, keep its newest
    // entries. Then fill remaining capacity with the latest activity entries.
    if timestamps.len() > MAX_LABELLED_TIMESTAMPS {
        timestamps = timestamps
            .into_iter()
            .rev()
            .take(MAX_LABELLED_TIMESTAMPS)
            .collect();
    }
    for timestamp in board
        .activity
        .iter()
        .rev()
        .take(MAX_LABELLED_TIMESTAMPS)
        .map(|line| line.at_ms)
        .filter(|timestamp| *timestamp > 0)
    {
        if timestamps.len() == MAX_LABELLED_TIMESTAMPS {
            break;
        }
        timestamps.insert(timestamp);
    }
    timestamps
}

fn history_timestamps(board: &Board) -> BTreeSet<u64> {
    // The instants rows wait for wear the same day and clock labels.
    let waited_for = board
        .rows
        .iter()
        .flat_map(|row| &row.watches)
        .flat_map(|watch| &watch.conditions)
        .filter_map(|cond| cond.at_ms);
    // What a row owes: the time a step came due and the instants it waits for.
    let owed = board
        .rows
        .iter()
        .flat_map(|row| &row.owes)
        .flat_map(|item| {
            item.conditions
                .iter()
                .filter_map(|cond| cond.at_ms)
                .chain(item.due_at_ms)
                .chain(item.next_at_ms)
        });
    let mut timestamps: BTreeSet<u64> = board
        .row_history
        .values()
        .flatten()
        .map(|event| event.at_ms)
        .chain(waited_for)
        .chain(owed)
        .filter(|timestamp| *timestamp > 0)
        .collect();
    while timestamps.len() > MAX_HISTORY_TIMESTAMPS {
        timestamps.pop_first();
    }
    timestamps
}

/// Hour of the local morning at which wt's days turn.
const DAY_STARTS_AT_HOUR: u8 = 4;

/// The local day a timestamp belongs to wherever wt groups by day (the
/// history list, a worktree's history, the instants rows wait for). A day
/// runs from 04:00AM to 04:00AM, so work past midnight stays with the
/// evening it belongs to.
pub fn local_display_day(timestamp_ms: u64) -> Option<time::Date> {
    let (year, month, day, hour, ..) = local_time_components(timestamp_ms)?;
    let date =
        time::Date::from_calendar_date(year, time::Month::try_from(month).ok()?, day).ok()?;
    if hour < DAY_STARTS_AT_HOUR {
        date.previous_day()
    } else {
        Some(date)
    }
}

/// [`local_display_day`] as a day count.
fn local_day(timestamp_ms: u64) -> Option<i64> {
    local_display_day(timestamp_ms).map(|date| i64::from(date.to_julian_day()))
}

/// Day and clock labels for a worktree's history: `today`, `yesterday` or a
/// date such as `Mon 23 Nov`, and `02:32PM`; and the terse label a narrow
/// column takes, as `wt_core::watch::terse_instant` words it.
fn history_stamps(timestamps: Vec<u64>, today: i64) -> BTreeMap<u64, wt_board::LocalStamp> {
    timestamps
        .into_iter()
        .filter_map(|timestamp_ms| {
            let (.., hour, minute, _) = local_time_components(timestamp_ms)?;
            let date = local_display_day(timestamp_ms)?;
            let (month, day) = (date.month(), date.day());
            let ago = today - i64::from(date.to_julian_day());
            let clock = wt_core::clock_time(hour, minute);
            let terse = match ago {
                0 => clock.clone(),
                -6..=6 => format!("{} {clock}", &date.weekday().to_string()[..3]),
                _ => format!("{} {day} {clock}", &month.to_string()[..3]),
            };
            let day = match ago {
                0 => "today".to_owned(),
                1 => "yesterday".to_owned(),
                // Only a time a row waits for lies ahead.
                -1 => "tomorrow".to_owned(),
                _ => {
                    let weekday = date.weekday().to_string();
                    let month = month.to_string();
                    format!("{} {day} {}", &weekday[..3], &month[..3])
                }
            };
            Some((timestamp_ms, wt_board::LocalStamp { day, clock, terse }))
        })
        .collect()
}

#[cfg(unix)]
fn local_time_labels(timestamps: Vec<u64>) -> BTreeMap<u64, String> {
    timestamps
        .into_iter()
        .filter_map(|timestamp_ms| {
            let (_, _, _, hour, minute, _) = local_time_components(timestamp_ms)?;
            Some((timestamp_ms, wt_core::clock_time(hour, minute)))
        })
        .collect()
}

#[cfg(not(unix))]
fn local_time_labels(_timestamps: Vec<u64>) -> BTreeMap<u64, String> {
    BTreeMap::new()
}

/// Return calendar components in the host's local timezone. The caller must
/// use this only on a background/source task; libc timezone lookup is not an
/// input- or render-thread operation.
#[cfg(unix)]
pub fn local_time_components(timestamp_ms: u64) -> Option<(i32, u8, u8, u8, u8, u8)> {
    let seconds = i64::try_from(timestamp_ms / 1_000).ok()?;
    #[cfg(target_pointer_width = "64")]
    let seconds: libc::time_t = seconds;
    #[cfg(not(target_pointer_width = "64"))]
    let seconds: libc::time_t = seconds.try_into().ok()?;
    let mut broken_down = std::mem::MaybeUninit::<libc::tm>::uninit();
    // `localtime_r` writes the full tm value and uses process-local timezone
    // state without sharing static storage with other workers.
    let result = unsafe { libc::localtime_r(&seconds, broken_down.as_mut_ptr()) };
    if result.is_null() {
        return None;
    }
    let broken_down = unsafe { broken_down.assume_init() };
    Some((
        broken_down.tm_year + 1900,
        u8::try_from(broken_down.tm_mon + 1).ok()?,
        u8::try_from(broken_down.tm_mday).ok()?,
        u8::try_from(broken_down.tm_hour).ok()?,
        u8::try_from(broken_down.tm_min).ok()?,
        u8::try_from(broken_down.tm_sec).ok()?,
    ))
}

#[cfg(not(unix))]
pub fn local_time_components(_timestamp_ms: u64) -> Option<(i32, u8, u8, u8, u8, u8)> {
    None
}

/// How many minutes the host's local time is ahead of UTC at that instant.
/// Like [`local_time_components`], not for an input or render thread.
#[cfg(unix)]
pub fn local_utc_offset_minutes(timestamp_ms: u64) -> Option<i32> {
    let seconds = i64::try_from(timestamp_ms / 1_000).ok()?;
    #[cfg(target_pointer_width = "64")]
    let seconds: libc::time_t = seconds;
    #[cfg(not(target_pointer_width = "64"))]
    let seconds: libc::time_t = seconds.try_into().ok()?;
    let mut broken_down = std::mem::MaybeUninit::<libc::tm>::uninit();
    let result = unsafe { libc::localtime_r(&seconds, broken_down.as_mut_ptr()) };
    if result.is_null() {
        return None;
    }
    let broken_down = unsafe { broken_down.assume_init() };
    i32::try_from(broken_down.tm_gmtoff / 60).ok()
}

#[cfg(not(unix))]
pub fn local_utc_offset_minutes(_timestamp_ms: u64) -> Option<i32> {
    None
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use wt_board::{ActivityLine, AttentionLine, Board};
    use wt_core::Domain;
    use wt_runtime::{SourceSnapshot, SourceState, TaskScope, derived_channel};

    use super::{history_stamps, local_day, overlay, visible_timestamps};

    #[cfg(unix)]
    #[test]
    fn history_labels_name_the_day_relative_to_today_and_the_clock() {
        const DAY_MS: u64 = 86_400_000;
        // Local noon, so a day either side stays clear of any DST shift.
        let now = 1_795_000_000_000;
        let (.., hour, minute, second) = super::local_time_components(now).unwrap();
        let noon = now + 12 * 3_600_000
            - (u64::from(hour) * 3_600 + u64::from(minute) * 60 + u64::from(second)) * 1_000;
        let today = local_day(noon).unwrap();
        let stamps = history_stamps(vec![noon, noon - DAY_MS, noon - 9 * DAY_MS], today);
        assert_eq!(stamps[&noon].day, "today");
        assert_eq!(stamps[&noon].clock, "12:00PM");
        assert_eq!(stamps[&(noon - DAY_MS)].day, "yesterday");
        let earlier = stamps[&(noon - 9 * DAY_MS)]
            .day
            .split(' ')
            .collect::<Vec<_>>();
        assert_eq!(
            earlier.len(),
            3,
            "weekday, day of month, month: {earlier:?}"
        );
        assert_eq!((earlier[0].len(), earlier[2].len()), (3, 3));
        assert!(earlier[1].parse::<u8>().is_ok());
        // The same instant reads as yesterday once the day has turned.
        assert_eq!(
            history_stamps(vec![noon], today + 1)[&noon].day,
            "yesterday"
        );
        // A day turns at 04:00AM, as the history list's do: 03:00AM the
        // next morning is still today, 05:00AM is tomorrow.
        let hour_ms = 3_600_000;
        assert_eq!(
            history_stamps(vec![noon + 15 * hour_ms], today)[&(noon + 15 * hour_ms)].day,
            "today"
        );
        assert_eq!(
            history_stamps(vec![noon + 17 * hour_ms], today)[&(noon + 17 * hour_ms)].day,
            "tomorrow"
        );
        // A time a row waits for lies ahead.
        assert_eq!(
            history_stamps(vec![noon + DAY_MS], today)[&(noon + DAY_MS)].day,
            "tomorrow"
        );
        // The terse label: the clock today, the weekday within six days,
        // the date beyond.
        assert_eq!(stamps[&noon].terse, "12:00PM");
        let near = &stamps[&(noon - DAY_MS)].terse;
        assert!(near.len() == 11 && near.ends_with(" 12:00PM"), "{near}");
        let far = stamps[&(noon - 9 * DAY_MS)]
            .terse
            .split(' ')
            .collect::<Vec<_>>();
        assert_eq!(
            (far[0], far[1], far[2]),
            (earlier[2], earlier[1], "12:00PM")
        );
    }

    #[test]
    fn the_instants_rows_wait_for_are_labelled_with_their_history() {
        let board = Board {
            rows: vec![wt_board::BoardRow {
                watches: vec![wt_board::WatchView {
                    conditions: vec![
                        wt_board::WatchConditionView {
                            at_ms: Some(1_800_000_000_000),
                            ..Default::default()
                        },
                        wt_board::WatchConditionView::default(),
                    ],
                    ..Default::default()
                }],
                owes: vec![
                    wt_board::OwedView {
                        due_at_ms: Some(1_750_000_000_000),
                        ..wt_board::OwedView::new(
                            wt_core::OwedKind::Step,
                            wt_core::OwedState::Due,
                            "confirm the logs",
                        )
                    },
                    wt_board::OwedView {
                        next_at_ms: Some(1_860_000_000_000),
                        conditions: vec![wt_board::WatchConditionView {
                            at_ms: Some(1_850_000_000_000),
                            ..Default::default()
                        }],
                        ..wt_board::OwedView::new(
                            wt_core::OwedKind::Step,
                            wt_core::OwedState::Waiting,
                            "rerun the check",
                        )
                    },
                ],
                ..Default::default()
            }],
            row_history: [(
                "one".to_owned(),
                vec![wt_core::WorktreeEvent {
                    at_ms: 1_700_000_000_000,
                    event: wt_core::WorktreeEventKind::Conflict { resolved: true },
                }],
            )]
            .into(),
            ..Board::default()
        };
        assert_eq!(
            super::history_timestamps(&board)
                .into_iter()
                .collect::<Vec<_>>(),
            [
                1_700_000_000_000,
                1_750_000_000_000,
                1_800_000_000_000,
                1_850_000_000_000,
                1_860_000_000_000
            ]
        );
    }

    #[tokio::test]
    async fn overlay_labels_every_row_history_timestamp() {
        let scope = TaskScope::new();
        let (input, input_publisher) = derived_channel(&scope, "test");
        let output = overlay(&scope, input);
        let mut updates = output.subscribe();
        let event = |at_ms| wt_core::WorktreeEvent {
            at_ms,
            event: wt_core::WorktreeEventKind::Conflict { resolved: true },
        };
        let board = |events: Vec<wt_core::WorktreeEvent>| {
            SourceSnapshot::test_live(
                Some(Board {
                    row_history: [("one".to_owned(), events)].into(),
                    ..Board::default()
                }),
                SourceState::Ready,
                Domain::History,
            )
        };
        input_publisher.publish(board(vec![
            event(1_700_000_000_000),
            event(1_700_000_100_000),
        ]));
        let labelled = |count: usize| {
            move |snapshot: &SourceSnapshot<Board>| {
                snapshot
                    .data()
                    .is_some_and(|board| board.history_times.len() == count)
            }
        };
        tokio::time::timeout(Duration::from_secs(1), updates.wait_for(labelled(2)))
            .await
            .unwrap()
            .unwrap();
        // A timestamp that left the board is dropped; a new one is added.
        input_publisher.publish(board(vec![
            event(1_700_000_100_000),
            event(1_700_000_200_000),
            event(1_700_000_300_000),
        ]));
        tokio::time::timeout(Duration::from_secs(1), updates.wait_for(labelled(3)))
            .await
            .unwrap()
            .unwrap();
        let times = updates.borrow().data().unwrap().history_times.clone();
        assert!(!times.contains_key(&1_700_000_000_000));
        assert!(times.values().all(|stamp| stamp.clock.len() == 7));
        scope.shutdown(Duration::from_secs(1)).await.unwrap();
    }

    #[test]
    fn timestamps_are_limited_to_the_current_visible_feed() {
        let board = Board {
            activity: (1..=500)
                .map(|at_ms| ActivityLine {
                    at_ms,
                    ..ActivityLine::default()
                })
                .collect(),
            attention: (501..=700)
                .map(|at_ms| AttentionLine {
                    at_ms,
                    ..AttentionLine::default()
                })
                .collect(),
            attention_seen_ms: 701,
            ..Board::default()
        };
        let timestamps = visible_timestamps(&board);
        assert_eq!(timestamps.len(), 701);
        assert!(timestamps.contains(&1));
        assert!(timestamps.contains(&700));
        assert!(timestamps.contains(&701));
    }

    #[tokio::test]
    async fn overlay_prepares_labels_and_forwards_refresh() {
        let scope = TaskScope::new();
        let (input, mut input_publisher) = derived_channel(&scope, "test");
        let output = overlay(&scope, input.clone());
        let mut updates = output.subscribe();
        let board = Board {
            activity: vec![ActivityLine {
                at_ms: 1_700_000_000_000,
                ..ActivityLine::default()
            }],
            attention: vec![AttentionLine {
                at_ms: 1_700_000_001_000,
                ..AttentionLine::default()
            }],
            attention_seen_ms: 1_700_000_002_000,
            ..Board::default()
        };
        input_publisher.publish(SourceSnapshot::test_live(
            Some(board),
            SourceState::Ready,
            Domain::Activity,
        ));
        tokio::time::timeout(
            Duration::from_secs(1),
            updates.wait_for(|snapshot| {
                snapshot
                    .data()
                    .is_some_and(|board| board.local_times.len() == 3)
            }),
        )
        .await
        .unwrap()
        .unwrap();
        let labels = updates.borrow().data().unwrap().local_times.clone();
        assert!(
            updates.borrow().domains()[&Domain::Activity].is_live(),
            "labels keep the board's provenance"
        );
        assert_eq!(labels.len(), 3);
        assert!(labels.values().all(|label| label.len() == 7));

        output.refresh();
        assert_eq!(
            tokio::time::timeout(Duration::from_secs(1), input_publisher.requested())
                .await
                .unwrap(),
            Some(())
        );
        scope.shutdown(Duration::from_secs(1)).await.unwrap();
    }
}
