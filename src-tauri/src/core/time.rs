use std::ops::Deref;

use jiff::civil::Time;
use serde::{Deserialize, Serialize};
use ts_rs::TS;

#[derive(Serialize, Deserialize, Debug, Clone, Default, TS)]
pub struct ShortTimes(#[ts(as = "Vec<String>")] Vec<Time>);

impl ShortTimes {
    #[must_use]
    pub fn new(mut times: Vec<Time>) -> Self {
        times.sort();
        times.dedup();
        ShortTimes(times)
    }

    #[must_use]
    pub fn earliest_after(&self, time: &Time) -> Option<Time> {
        self.0.iter().filter(|&&t| t > *time).min().copied()
    }

    #[must_use]
    pub fn first(&self) -> Option<Time> {
        self.0.first().copied()
    }
}

impl Deref for ShortTimes {
    type Target = Vec<Time>;

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

#[derive(Serialize, Deserialize, Debug, Clone, TS)]
#[serde(rename_all = "camelCase")]
#[ts(rename_all = "camelCase")]
pub struct TimeRange {
    #[ts(as = "String")]
    pub start: Time,
    #[ts(as = "String")]
    pub end: Time,
}

impl Default for TimeRange {
    fn default() -> Self {
        TimeRange {
            start: Time::MIN,
            end: Time::MIN,
        }
    }
}

impl TimeRange {
    #[must_use]
    pub fn contains(&self, time: &Time) -> bool {
        if (self.start == Time::MIN) && (self.end == Time::MIN) {
            // if both are 00:00, treat as full day
            true
        } else {
            self.start <= *time && *time <= self.end
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // ShortTimes tests
    #[test]
    fn short_times_new_sorts_and_deduplicates() {
        let times = vec![
            Time::new(14, 0, 0, 0).unwrap(),
            Time::new(9, 0, 0, 0).unwrap(),
            Time::new(14, 0, 0, 0).unwrap(), // duplicate
            Time::new(11, 0, 0, 0).unwrap(),
        ];

        let short_times = ShortTimes::new(times);

        // Validate sorting
        assert_eq!(short_times.0[0], Time::new(9, 0, 0, 0).unwrap());
        assert_eq!(short_times.0[1], Time::new(11, 0, 0, 0).unwrap());
        assert_eq!(short_times.0[2], Time::new(14, 0, 0, 0).unwrap());

        // Validate deduplication
        assert_eq!(short_times.0.len(), 3);
    }

    #[test]
    fn short_times_earliest_after_finds_next_time() {
        let times = vec![
            Time::new(9, 0, 0, 0).unwrap(),
            Time::new(14, 0, 0, 0).unwrap(),
            Time::new(18, 0, 0, 0).unwrap(),
        ];
        let short_times = ShortTimes::new(times);

        let current = Time::new(10, 0, 0, 0).unwrap();
        let next = short_times.earliest_after(&current);

        assert_eq!(next, Some(Time::new(14, 0, 0, 0).unwrap()));
    }

    #[test]
    fn short_times_earliest_after_returns_none_when_all_passed() {
        let times = vec![
            Time::new(9, 0, 0, 0).unwrap(),
            Time::new(14, 0, 0, 0).unwrap(),
        ];
        let short_times = ShortTimes::new(times);

        let current = Time::new(20, 0, 0, 0).unwrap();
        let next = short_times.earliest_after(&current);

        assert_eq!(next, None);
    }

    #[test]
    fn short_times_first_returns_earliest_time() {
        let times = vec![
            Time::new(14, 0, 0, 0).unwrap(),
            Time::new(9, 0, 0, 0).unwrap(),
        ];
        let short_times = ShortTimes::new(times);

        assert_eq!(short_times.first(), Some(Time::new(9, 0, 0, 0).unwrap()));
    }

    #[test]
    fn short_times_first_returns_none_when_empty() {
        let short_times = ShortTimes::new(vec![]);
        assert_eq!(short_times.first(), None);
    }

    // TimeRange tests
    #[test]
    fn time_range_contains_time_within_range() {
        let range = TimeRange {
            start: Time::new(9, 0, 0, 0).unwrap(),
            end: Time::new(17, 0, 0, 0).unwrap(),
        };

        let time = Time::new(12, 30, 0, 0).unwrap();
        assert!(range.contains(&time));
    }

    #[test]
    fn time_range_contains_start_boundary() {
        let range = TimeRange {
            start: Time::new(9, 0, 0, 0).unwrap(),
            end: Time::new(17, 0, 0, 0).unwrap(),
        };

        let time = Time::new(9, 0, 0, 0).unwrap();
        assert!(range.contains(&time));
    }

    #[test]
    fn time_range_contains_end_boundary() {
        let range = TimeRange {
            start: Time::new(9, 0, 0, 0).unwrap(),
            end: Time::new(17, 0, 0, 0).unwrap(),
        };

        let time = Time::new(17, 0, 0, 0).unwrap();
        assert!(range.contains(&time));
    }

    #[test]
    fn time_range_does_not_contain_time_before_start() {
        let range = TimeRange {
            start: Time::new(9, 0, 0, 0).unwrap(),
            end: Time::new(17, 0, 0, 0).unwrap(),
        };

        let time = Time::new(8, 59, 59, 0).unwrap();
        assert!(!range.contains(&time));
    }

    #[test]
    fn time_range_does_not_contain_time_after_end() {
        let range = TimeRange {
            start: Time::new(9, 0, 0, 0).unwrap(),
            end: Time::new(17, 0, 0, 0).unwrap(),
        };

        let time = Time::new(17, 0, 1, 0).unwrap();
        assert!(!range.contains(&time));
    }

    #[test]
    fn time_range_default() {
        let range = TimeRange::default();

        assert_eq!(range.start, Time::new(0, 0, 0, 0).unwrap());
        assert_eq!(range.end, Time::new(0, 0, 0, 0).unwrap());

        // Validate that a time in the middle of the day is contained
        let noon = Time::new(12, 0, 0, 0).unwrap();
        assert!(range.contains(&noon));
    }
}
