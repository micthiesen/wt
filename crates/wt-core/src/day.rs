//! A calendar day, and how long the person set a row aside.

use std::{fmt, str::FromStr};

use serde::{Deserialize, Serialize};

use crate::{
    time::{days_from_civil, days_in_month},
    watch::{MONTHS, civil_from_days},
};

const WEEKDAYS: [&str; 7] = ["Thu", "Fri", "Sat", "Sun", "Mon", "Tue", "Wed"];

/// A calendar day with no time and no zone, stored as `2026-12-28`. Which day
/// it is now is the caller's to say, in the person's local time.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct Day(i64);

impl Day {
    pub fn new(year: i64, month: i64, day: i64) -> Option<Self> {
        ((1..=12).contains(&month) && (1..=days_in_month(year, month)).contains(&day))
            .then(|| Self(days_from_civil(year, month, day)))
    }

    #[must_use]
    pub fn plus_days(self, days: i64) -> Self {
        Self(self.0 + days)
    }

    /// The same date a month on, or that month's last day when it is shorter.
    #[must_use]
    pub fn next_month(self) -> Self {
        let (year, month, day) = civil_from_days(self.0);
        let (year, month) = if month == 12 {
            (year + 1, 1)
        } else {
            (year, month + 1)
        };
        Self(days_from_civil(
            year,
            month,
            day.min(days_in_month(year, month)),
        ))
    }

    /// `Mon Dec 28`.
    pub fn label(self) -> String {
        let (_, month, day) = civil_from_days(self.0);
        format!(
            "{} {} {day}",
            WEEKDAYS[self.0.rem_euclid(7) as usize],
            MONTHS[(month - 1) as usize],
        )
    }
}

impl fmt::Display for Day {
    fn fmt(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
        let (year, month, day) = civil_from_days(self.0);
        write!(out, "{year:04}-{month:02}-{day:02}")
    }
}

impl FromStr for Day {
    type Err = String;

    fn from_str(text: &str) -> Result<Self, Self::Err> {
        let mut parts = text.splitn(3, '-').map(str::parse::<i64>);
        match (parts.next(), parts.next(), parts.next()) {
            (Some(Ok(year)), Some(Ok(month)), Some(Ok(day))) => Self::new(year, month, day),
            _ => None,
        }
        .ok_or_else(|| format!("not a day: {text:?}"))
    }
}

impl TryFrom<String> for Day {
    type Error = String;

    fn try_from(text: String) -> Result<Self, Self::Error> {
        text.parse()
    }
}

impl From<Day> for String {
    fn from(day: Day) -> Self {
        day.to_string()
    }
}

/// How long a row is set aside for.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SetAside {
    /// Until the person brings it back.
    Open,
    /// It is back on the board when this day starts.
    Until(Day),
}

impl SetAside {
    pub fn until(self) -> Option<Day> {
        match self {
            Self::Open => None,
            Self::Until(day) => Some(day),
        }
    }

    /// Whether its day has come. While today is unknown nothing has.
    pub fn over(self, today: Option<Day>) -> bool {
        self.until()
            .zip(today)
            .is_some_and(|(until, today)| until <= today)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn day(text: &str) -> Day {
        text.parse().unwrap()
    }

    #[test]
    fn days_are_counted_and_named_by_the_calendar() {
        let friday = day("2026-12-25");
        assert_eq!(friday.label(), "Fri Dec 25");
        assert_eq!(friday.plus_days(3).label(), "Mon Dec 28");
        assert_eq!(friday.plus_days(14).to_string(), "2027-01-08");
        assert_eq!(friday.next_month(), day("2027-01-25"));
        // A shorter month ends the day it ends.
        assert_eq!(day("2027-01-31").next_month(), day("2027-02-28"));
        assert_eq!(day("2028-01-31").next_month(), day("2028-02-29"));
        assert_eq!(day("1969-12-31").label(), "Wed Dec 31");
    }

    #[test]
    fn a_day_reads_back_as_stored_and_nothing_else_does() {
        assert_eq!(
            serde_json::to_string(&day("2026-12-28")).unwrap(),
            "\"2026-12-28\""
        );
        for text in ["", "2026-12", "2026-13-01", "2026-02-29", "tomorrow"] {
            assert!(text.parse::<Day>().is_err(), "{text}");
        }
    }

    #[test]
    fn a_row_is_back_when_its_day_starts() {
        let monday = SetAside::Until(day("2026-12-28"));
        assert!(!monday.over(Some(day("2026-12-27"))));
        assert!(monday.over(Some(day("2026-12-28"))));
        // The computer slept through it.
        assert!(monday.over(Some(day("2027-01-02"))));
        assert!(!monday.over(None));
        assert!(!SetAside::Open.over(Some(day("2099-01-01"))));
    }
}
