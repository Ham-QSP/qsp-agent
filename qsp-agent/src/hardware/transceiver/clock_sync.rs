/*
This program is free software: you can redistribute it and/or modify
it under the terms of the GNU General Public License as published by
the Free Software Foundation, either version 3 of the License,
or (at your option) any later version.

This program is distributed in the hope that it will be useful, but
WITHOUT ANY WARRANTY; without even the implied warranty of
MERCHANTABILITY or FITNESS FOR A PARTICULAR PURPOSE. See the GNU
General Public License for more details.

You should have received a copy of the GNU General Public License
along with this program. If not, see <https://www.gnu.org/licenses/>
 */

use chrono::{DateTime, Datelike, FixedOffset, NaiveDate, TimeDelta, Timelike};
use hamlib::hamlib::RigClockCaps;
use hamlib::rig::RigClock;
use std::time::Duration;
use tracing::{info, warn};

/// The difference between the clock of the rig and the one of the host that is not worth a correction.
pub(crate) const CLOCK_TOLERANCE: TimeDelta = TimeDelta::seconds(5);

/// The length of the minute a rig that keeps no seconds (the IC-7300) cannot tell apart.
const MINUTE: TimeDelta = TimeDelta::seconds(60);

#[derive(Debug, PartialEq)]
pub(crate) enum ClockCheck {
    OnTime,
    /// The rig has to be set. `by` is the host minus the rig, `None` when the clock of the rig makes no date.
    Off {
        by: Option<TimeDelta>,
    },
}

/// What came of the synchronization of the clock of the rig.
#[derive(Debug, PartialEq)]
pub(crate) enum ClockSync {
    NotSupported,
    OnTime,
    /// The clock was set to the time of the host. `was_off_by` is as in `ClockCheck::Off`.
    Synced {
        was_off_by: Option<TimeDelta>,
    },
    Failed(String),
}

impl ClockSync {
    pub(crate) fn log(&self) {
        match self {
            Self::NotSupported => {
                info!("The rig has no clock Hamlib can set: syncTime ignored")
            }
            Self::OnTime => info!("The rig clock is on time"),
            Self::Synced {
                was_off_by: Some(by),
            } => info!(
                "The rig clock was off by {} s: set to the time of the host",
                by.num_seconds()
            ),
            Self::Synced { was_off_by: None } => {
                info!("The rig clock was unreadable: set to the time of the host")
            }
            Self::Failed(message) => warn!("Failed to sync the rig clock: {message}"),
        }
    }
}

/// The clock of the rig is synchronized only when it can be read and set.
pub(crate) fn clock_sync_supported(caps: &RigClockCaps) -> bool {
    caps.readable && caps.settable
}

/// The instant the clock of the rig tells, `None` when it is no valid date, time or offset to UTC.
fn rig_time(clock: &RigClock) -> Option<DateTime<FixedOffset>> {
    let offset = utc_offset(clock.utc_offset)?;
    let date = NaiveDate::from_ymd_opt(
        clock.year,
        u32::try_from(clock.month).ok()?,
        u32::try_from(clock.day).ok()?,
    )?;
    let time = date.and_hms_milli_opt(
        u32::try_from(clock.hour).ok()?,
        u32::try_from(clock.min).ok()?,
        u32::try_from(clock.sec).ok()?,
        clock.msec.max(0.0) as u32,
    )?;
    time.and_local_timezone(offset).single()
}

/// The offset to UTC from the hours and minutes of hamlib (+01:00 is 100, -05:30 is -530).
fn utc_offset(hours_minutes: i32) -> Option<FixedOffset> {
    let (hours, minutes) = (hours_minutes.abs() / 100, hours_minutes.abs() % 100);
    if minutes > 59 {
        return None;
    }
    let seconds = (hours * 3600 + minutes * 60) * hours_minutes.signum();
    FixedOffset::east_opt(seconds)
}

/// The clock to write to the rig for the time of the host, with its offset to UTC.
pub(crate) fn rig_clock_from_host(now: DateTime<FixedOffset>) -> RigClock {
    let offset_seconds = now.offset().local_minus_utc();
    let offset = offset_seconds.abs();
    RigClock {
        year: now.year(),
        month: now.month() as i32,
        day: now.day() as i32,
        hour: now.hour() as i32,
        min: now.minute() as i32,
        sec: now.second() as i32,
        msec: f64::from(now.nanosecond() % 1_000_000_000) / 1_000_000.0,
        utc_offset: (offset / 3600 * 100 + offset % 3600 / 60) * offset_seconds.signum(),
    }
}

/// Whether the clock of the rig tells the time of the host, to within `CLOCK_TOLERANCE`.
///
/// A rig that keeps no seconds (it answers 0 for them) is behind by up to a minute without being wrong. The offset
/// to UTC counts too: the rig shows a wrong local time when its offset is not the one of the host.
pub(crate) fn check_clock(rig: &RigClock, host: DateTime<FixedOffset>) -> ClockCheck {
    let Some(rig_at) = rig_time(rig) else {
        return ClockCheck::Off { by: None };
    };
    let by = host - rig_at;
    let minutes_only = rig.sec == 0 && rig.msec == 0.0;
    let on_time = rig_at.offset() == host.offset()
        && by >= -CLOCK_TOLERANCE
        && if minutes_only {
            by < MINUTE + CLOCK_TOLERANCE
        } else {
            by <= CLOCK_TOLERANCE
        };
    if on_time {
        ClockCheck::OnTime
    } else {
        ClockCheck::Off { by: Some(by) }
    }
}

/// The time until the start of the next minute of the host, when a rig that keeps no seconds is set exactly.
pub(crate) fn wait_for_next_minute(now: DateTime<FixedOffset>) -> Duration {
    let into_minute = Duration::new(u64::from(now.second()), now.nanosecond() % 1_000_000_000);
    if into_minute.is_zero() {
        Duration::ZERO
    } else {
        Duration::from_secs(60) - into_minute
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn host(time: &str) -> DateTime<FixedOffset> {
        DateTime::parse_from_rfc3339(time).unwrap()
    }

    fn rig(hour: i32, min: i32, sec: i32, utc_offset: i32) -> RigClock {
        RigClock {
            year: 2026,
            month: 12,
            day: 14,
            hour,
            min,
            sec,
            msec: 0.0,
            utc_offset,
        }
    }

    #[test]
    fn a_rig_without_a_settable_clock_is_not_synced() {
        let caps = |readable, settable| RigClockCaps { readable, settable };
        assert!(clock_sync_supported(&caps(true, true)));
        assert!(!clock_sync_supported(&caps(true, false)));
        assert!(!clock_sync_supported(&caps(false, true)));
    }

    #[test]
    fn every_outcome_is_logged() {
        ClockSync::NotSupported.log();
        ClockSync::OnTime.log();
        ClockSync::Synced {
            was_off_by: Some(TimeDelta::seconds(640)),
        }
        .log();
        ClockSync::Synced { was_off_by: None }.log();
        ClockSync::Failed("Timed out".to_string()).log();
    }

    #[test]
    fn a_rig_within_five_seconds_is_on_time() {
        assert_eq!(
            check_clock(&rig(12, 0, 37, 100), host("2026-12-14T12:00:40+01:00")),
            ClockCheck::OnTime
        );
        assert_eq!(
            check_clock(&rig(12, 0, 34, 100), host("2026-12-14T12:00:40+01:00")),
            ClockCheck::Off {
                by: Some(TimeDelta::seconds(6))
            }
        );
    }

    #[test]
    fn a_clock_without_seconds_is_on_time_within_its_minute() {
        assert_eq!(
            check_clock(&rig(12, 0, 0, 100), host("2026-12-14T12:00:59+01:00")),
            ClockCheck::OnTime
        );
        assert_eq!(
            check_clock(&rig(12, 0, 0, 100), host("2026-12-14T12:01:04+01:00")),
            ClockCheck::OnTime
        );
        assert_eq!(
            check_clock(&rig(12, 0, 0, 100), host("2026-12-14T12:01:06+01:00")),
            ClockCheck::Off {
                by: Some(TimeDelta::seconds(66))
            }
        );
    }

    #[test]
    fn a_rig_ahead_is_not_on_time() {
        assert_eq!(
            check_clock(&rig(12, 1, 0, 100), host("2026-12-14T12:00:54+01:00")),
            ClockCheck::Off {
                by: Some(TimeDelta::seconds(-6))
            }
        );
    }

    #[test]
    fn a_rig_with_another_utc_offset_is_not_on_time() {
        // The same instant: 11:00 at +00:00 and 12:00 at +01:00
        assert!(matches!(
            check_clock(&rig(11, 0, 0, 0), host("2026-12-14T12:00:00+01:00")),
            ClockCheck::Off { .. }
        ));
    }

    #[test]
    fn an_invalid_rig_clock_is_not_on_time() {
        let mut never_set = rig(0, 0, 0, 0);
        never_set.month = 0;
        assert_eq!(
            check_clock(&never_set, host("2026-12-14T12:00:00+01:00")),
            ClockCheck::Off { by: None }
        );
        // An offset that is no hours and minutes
        assert_eq!(
            check_clock(&rig(12, 0, 0, 175), host("2026-12-14T12:00:00+01:00")),
            ClockCheck::Off { by: None }
        );
    }

    #[test]
    fn the_host_clock_is_written_with_its_utc_offset_in_hours_and_minutes() {
        assert_eq!(
            rig_clock_from_host(host("2026-12-14T12:00:00+01:00")).utc_offset,
            100
        );
        assert_eq!(
            rig_clock_from_host(host("2026-12-14T12:00:00-05:30")).utc_offset,
            -530
        );
        let clock = rig_clock_from_host(host("2026-12-14T12:34:56.250+01:00"));
        assert_eq!(
            (clock.year, clock.month, clock.day, clock.hour, clock.min),
            (2026, 12, 14, 12, 34)
        );
        assert_eq!((clock.sec, clock.msec), (56, 250.0));
    }

    #[test]
    fn the_clock_is_written_at_the_start_of_the_next_minute() {
        assert_eq!(
            wait_for_next_minute(host("2026-12-14T12:00:40.250+01:00")),
            Duration::from_millis(19_750)
        );
        assert_eq!(
            wait_for_next_minute(host("2026-12-14T12:00:00+01:00")),
            Duration::ZERO
        );
    }
}
