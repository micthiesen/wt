//! When a routine is due: five cron fields read in local time.
//!
//! Local time comes from an offset function, so that a clock change is
//! handled in one place: a wall time the clock skips runs as much later as it
//! skipped, and one that happens twice runs at the first.

use crate::watch::civil_from_days;

const MINUTE_MS: i64 = 60_000;
const DAY_MS: i64 = 86_400_000;
/// Longest gap between two occurrences: 29 February across a century that is
/// not a leap year.
const HORIZON_DAYS: i64 = 8 * 366 + 1;

const MONTHS: [&str; 12] = [
    "jan", "feb", "mar", "apr", "may", "jun", "jul", "aug", "sep", "oct", "nov", "dec",
];
const WEEKDAYS: [&str; 7] = ["sun", "mon", "tue", "wed", "thu", "fri", "sat"];

/// How many minutes local time is ahead of UTC at an instant.
pub type Offset<'a> = &'a dyn Fn(i64) -> i32;

/// A parsed schedule: `minute hour day-of-month month day-of-week`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Schedule {
    minutes: u64,
    hours: u64,
    days: u64,
    months: u64,
    weekdays: u64,
    /// Whether day of month and day of week both restrict, in which case cron
    /// runs on a day that matches either.
    either_day: bool,
}

struct Field {
    name: &'static str,
    min: u32,
    max: u32,
    names: &'static [&'static str],
}

impl Field {
    fn value(&self, text: &str) -> Result<u32, String> {
        let lower = text.to_ascii_lowercase();
        if let Some(index) = self.names.iter().position(|name| *name == lower) {
            return Ok(index as u32 + self.min);
        }
        text.parse::<u32>()
            .ok()
            .filter(|value| (self.min..=self.max).contains(value))
            .ok_or_else(|| {
                format!(
                    "{} \"{text}\" is not between {} and {}",
                    self.name, self.min, self.max
                )
            })
    }

    fn parse(&self, text: &str) -> Result<u64, String> {
        let mut bits = 0;
        for part in text.split(',') {
            let (range, step) = match part.split_once('/') {
                Some((range, step)) => {
                    let step = step
                        .parse::<u32>()
                        .ok()
                        .filter(|step| (1..=self.max).contains(step))
                        .ok_or_else(|| format!("{} has a bad step in \"{part}\"", self.name))?;
                    (range, Some(step))
                }
                None => (part, None),
            };
            let (first, last) = if range == "*" {
                (self.min, self.max)
            } else if let Some((first, last)) = range.split_once('-') {
                (self.value(first)?, self.value(last)?)
            } else {
                let value = self.value(range)?;
                // `5/10` counts on from 5, as cron does.
                (value, if step.is_some() { self.max } else { value })
            };
            if first > last {
                return Err(format!("{} range \"{range}\" runs backwards", self.name));
            }
            for value in (first..=last).step_by(step.unwrap_or(1) as usize) {
                bits |= 1 << value;
            }
        }
        Ok(bits)
    }
}

impl Schedule {
    pub fn parse(text: &str) -> Result<Self, String> {
        let fields: Vec<&str> = text.split_whitespace().collect();
        let [minutes, hours, days, months, weekdays] = fields[..] else {
            return Err(format!(
                "\"{text}\" needs five fields: minute hour day-of-month month day-of-week, such as \"0 9 * * mon\""
            ));
        };
        let field = |name, min, max, names| Field {
            name,
            min,
            max,
            names,
        };
        let mut weekday_bits = field("day of week", 0, 7, &WEEKDAYS).parse(weekdays)?;
        // Sunday is 0 and 7.
        weekday_bits = (weekday_bits | (weekday_bits >> 7)) & 0x7f;
        let schedule = Self {
            minutes: field("minute", 0, 59, &[]).parse(minutes)?,
            hours: field("hour", 0, 23, &[]).parse(hours)?,
            days: field("day of month", 1, 31, &[]).parse(days)?,
            months: field("month", 1, 12, &MONTHS).parse(months)?,
            weekdays: weekday_bits,
            either_day: !days.starts_with('*') && !weekdays.starts_with('*'),
        };
        if schedule.next_after(0, &|_| 0).is_none() {
            return Err(format!("\"{text}\" names a date that never comes"));
        }
        Ok(schedule)
    }

    fn on_day(&self, day: i64) -> bool {
        let (_, month, date) = civil_from_days(day);
        // 1 January 1970 was a Thursday.
        let weekday = (day + 4).rem_euclid(7);
        let (date, weekday) = (
            self.days >> date & 1 == 1,
            self.weekdays >> weekday & 1 == 1,
        );
        self.months >> month & 1 == 1
            && if self.either_day {
                date || weekday
            } else {
                date && weekday
            }
    }

    /// The instants the schedule names on one local day.
    fn instants(&self, day: i64, offset: Offset<'_>) -> impl Iterator<Item = i64> {
        let mut instants = Vec::new();
        if self.on_day(day) {
            for hour in (0..24).filter(|hour| self.hours >> hour & 1 == 1) {
                for minute in (0..60).filter(|minute| self.minutes >> minute & 1 == 1) {
                    let wall = day * DAY_MS + (hour * 60 + minute) * MINUTE_MS;
                    instants.push(instant_of(wall, offset));
                }
            }
        }
        instants.into_iter()
    }

    /// The first occurrence after `now_ms`.
    pub fn next_after(&self, now_ms: i64, offset: Offset<'_>) -> Option<i64> {
        let today = local_day(now_ms, offset);
        // From yesterday: a skipped wall time can land on the next day.
        (today - 1..=today + HORIZON_DAYS).find_map(|day| {
            self.instants(day, offset)
                .filter(|instant| *instant > now_ms)
                .min()
        })
    }

    /// The last occurrence at or before `now_ms`.
    pub fn latest(&self, now_ms: i64, offset: Offset<'_>) -> Option<i64> {
        let today = local_day(now_ms, offset);
        (today - HORIZON_DAYS..=today).rev().find_map(|day| {
            self.instants(day, offset)
                .filter(|instant| *instant <= now_ms)
                .max()
        })
    }
}

fn local_day(now_ms: i64, offset: Offset<'_>) -> i64 {
    (now_ms + i64::from(offset(now_ms)) * MINUTE_MS).div_euclid(DAY_MS)
}

/// The instant a local wall time names. The offset in force the day before is
/// tried first: it gives the earlier of two instants, and for a skipped time
/// the one as far after the change as the time was into the gap.
fn instant_of(wall_ms: i64, offset: Offset<'_>) -> i64 {
    let before = offset(wall_ms - DAY_MS);
    let after = offset(wall_ms + DAY_MS);
    let at = |minutes: i32| wall_ms - i64::from(minutes) * MINUTE_MS;
    if offset(at(before)) != before && offset(at(after)) == after {
        at(after)
    } else {
        at(before)
    }
}

/// `dec23` for the local date of an instant.
pub fn day_label(at_ms: i64, offset: Offset<'_>) -> String {
    let (_, month, date) = civil_from_days(local_day(at_ms, offset));
    format!("{}{date}", MONTHS[(month - 1) as usize])
}

/// `2026-12-23` for the local date of an instant.
pub fn iso_day(at_ms: i64, offset: Offset<'_>) -> String {
    let (year, month, date) = civil_from_days(local_day(at_ms, offset));
    format!("{year:04}-{month:02}-{date:02}")
}

/// The instant of a local wall time, for tests that name one.
#[cfg(test)]
pub(crate) fn wall(
    (year, month, day): (i64, i64, i64),
    (hour, minute): (i64, i64),
    offset: Offset<'_>,
) -> i64 {
    instant_of(
        crate::time::days_from_civil(year, month, day) * DAY_MS + (hour * 60 + minute) * MINUTE_MS,
        offset,
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::time::days_from_civil;

    /// New York around its 2026 changes: 8 March 07:00 UTC and 1 November
    /// 06:00 UTC.
    fn new_york(at_ms: i64) -> i32 {
        let day = |year, month, day, hour: i64| {
            days_from_civil(year, month, day) * DAY_MS + hour * 3_600_000
        };
        if (day(2026, 3, 8, 7)..day(2026, 11, 1, 6)).contains(&at_ms) {
            -240
        } else {
            -300
        }
    }

    fn after(text: &str, from: i64) -> i64 {
        Schedule::parse(text)
            .unwrap()
            .next_after(from, &new_york)
            .unwrap()
    }

    #[test]
    fn fields_take_lists_ranges_steps_and_names() {
        let from = wall((2026, 12, 23), (10, 0), &new_york); // a Wednesday
        let cases = [
            ("0 9 * * mon", (12, 28), (9, 0)),
            ("0 9 * * 1", (12, 28), (9, 0)),
            ("30 8 * * mon-fri", (12, 24), (8, 30)),
            ("0 9 * * 7", (12, 27), (9, 0)),
            ("*/20 * * * *", (12, 23), (10, 20)),
            ("5/20 10 * * *", (12, 23), (10, 5)),
            ("0 6,18 * * *", (12, 23), (18, 0)),
            ("0 0 31 dec *", (12, 31), (0, 0)),
            // Both day fields restrict: either one matching is enough.
            ("0 9 25 * sun", (12, 25), (9, 0)),
        ];
        for (text, (month, day), time) in cases {
            assert_eq!(
                after(text, from),
                wall((2026, month, day), time, &new_york),
                "{text}"
            );
        }
    }

    #[test]
    fn mistakes_are_named() {
        for (text, problem) in [
            ("0 9 * *", "needs five fields"),
            ("", "needs five fields"),
            ("60 9 * * *", "minute \"60\" is not between 0 and 59"),
            ("0 9 * * funday", "day of week \"funday\""),
            ("0 9 * * fri-mon", "runs backwards"),
            ("*/0 * * * *", "bad step"),
            ("0 9 31 feb *", "never comes"),
            ("0 9 0 * *", "day of month \"0\""),
        ] {
            let error = Schedule::parse(text).unwrap_err();
            assert!(error.contains(problem), "{text}: {error}");
        }
    }

    #[test]
    fn a_skipped_hour_shifts_and_a_repeated_one_runs_once() {
        let half_past = |day| wall((2026, 3, day), (2, 30), &new_york);
        // 8 March has no 02:30; the run is at 03:30 daylight time.
        assert_eq!(half_past(8), wall((2026, 3, 8), (3, 30), &new_york));
        assert_eq!(after("30 2 * * *", half_past(7)), half_past(8));
        assert_eq!(after("30 2 * * *", half_past(8)), half_past(9));
        assert_eq!(half_past(9) - half_past(8), 23 * 3_600_000);
        // 1 November has 01:30 twice; the second is not another run.
        let first = after("30 1 * * *", wall((2026, 10, 31), (12, 0), &new_york));
        assert_eq!(
            first,
            days_from_civil(2026, 11, 1) * DAY_MS + 330 * MINUTE_MS
        );
        assert_eq!(
            after("30 1 * * *", first),
            wall((2026, 11, 2), (1, 30), &new_york)
        );
    }

    #[test]
    fn latest_and_next_meet_at_each_occurrence() {
        let schedule = Schedule::parse("0 9 * * mon").unwrap();
        let monday = wall((2026, 12, 21), (9, 0), &new_york);
        assert_eq!(schedule.latest(monday, &new_york), Some(monday));
        assert_eq!(
            schedule.latest(monday - 1, &new_york),
            Some(monday - 7 * DAY_MS)
        );
        assert_eq!(
            schedule.next_after(monday, &new_york),
            Some(monday + 7 * DAY_MS)
        );
        let leap = Schedule::parse("0 0 29 feb *").unwrap();
        let next = leap.next_after(monday, &new_york).unwrap();
        assert_eq!(next, wall((2028, 2, 29), (0, 0), &new_york));
        assert_eq!(day_label(next, &new_york), "feb29");
        assert_eq!(iso_day(next, &new_york), "2028-02-29");
    }
}
