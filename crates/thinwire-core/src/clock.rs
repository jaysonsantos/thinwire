//! The clock and the time zone of the view (#120).
//!
//! A frontend formats every time from [`crate::View::now`], never from the
//! system clock directly. The app uses [`Clock::System`]. The demo scenarios
//! and tests use [`Clock::Fixed`], so a rendered screen is the same on each
//! run, on each date, and in each time zone.

use jiff::tz::{Offset, TimeZone};
use jiff::{Timestamp, ZonedDateTime};

/// Where "now" and the time zone come from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Clock {
    /// The system clock and the local time zone.
    #[default]
    System,
    /// A fixed time (Unix seconds) in a zone with a fixed UTC offset.
    Fixed { now: i64, utc_offset_secs: i32 },
}

impl Clock {
    /// A fixed time in UTC.
    #[must_use]
    pub const fn fixed_utc(now: i64) -> Self {
        Self::Fixed {
            now,
            utc_offset_secs: 0,
        }
    }

    /// Now, with the time zone of this clock and not one UTC offset. A
    /// frontend turns each message time into a local time with this zone, so
    /// each time gets the offset of its own date: the zone of the system keeps
    /// the daylight saving rules (Codex on #121).
    #[must_use]
    pub fn now(self) -> ZonedDateTime {
        match self {
            Self::System => ZonedDateTime::now(),
            Self::Fixed {
                now,
                utc_offset_secs,
            } => {
                // An offset out of range is UTC.
                let offset = Offset::from_seconds(utc_offset_secs).unwrap_or(Offset::UTC);
                Timestamp::from_second(now)
                    .unwrap_or_default()
                    .to_zoned_datetime(TimeZone::fixed(offset))
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_fixed_clock_is_the_same_on_each_call() {
        let clock = Clock::Fixed {
            now: 1_772_445_600,
            utc_offset_secs: 3_600,
        };
        assert_eq!(clock.now(), clock.now());
        let now = clock.now();
        assert_eq!(now.timestamp().as_second(), 1_772_445_600);
        assert_eq!(now.strftime("%H:%M").to_string(), "11:00");
    }
}
