//! Whether the station board's live times can be trusted right now.
//!
//! The board overlays Darwin's live times on the CIF timetable. When the
//! Darwin Push Port feed stalls, every row quietly falls back to `booked`
//! and a stalled feed looks like quiet trains. The `ingest_freshness` marker
//! of source [`common::darwin::FRESHNESS_SOURCE`] (`fetched_at`: the newest
//! Darwin message time, clamped by the writer to its clock plus two minutes)
//! says how old the newest live message is; [`decide`] turns that into the
//! board's `liveDataAvailable` / `liveDataAsOf`.
//!
//! Off by default (`STATION_BOARD_LIVE_STALE_NOTE`): with the switch off the
//! board always says `liveDataAvailable: true`, with no `liveDataAsOf`, and
//! the marker is not read.
//!
//! The feed has a normal silent gap most nights (about 02:08 to 02:48 UTC).
//! Inside the quiet window (default 02:00 to 03:00 UTC) the longer limit
//! applies, so that gap is not flagged.

use anyhow::{Context, Result, bail};
use chrono::{DateTime, NaiveTime, Timelike, Utc};
use sqlx::PgPool;

/// Turns the note on (chart `api.stationBoard.liveStaleNote`, default false).
pub const NOTE_ENV: &str = "STATION_BOARD_LIVE_STALE_NOTE";
/// Seconds of Darwin silence after which live times are unavailable.
pub const STALE_SECS_ENV: &str = "STATION_BOARD_LIVE_STALE_SECS";
/// The nightly quiet window, `HH:MM-HH:MM` UTC (may wrap midnight).
pub const QUIET_WINDOW_ENV: &str = "STATION_BOARD_LIVE_QUIET_WINDOW";
/// Seconds of silence tolerated inside the quiet window.
pub const QUIET_STALE_SECS_ENV: &str = "STATION_BOARD_LIVE_QUIET_STALE_SECS";

pub const DEFAULT_STALE_SECS: i64 = 900;
pub const DEFAULT_QUIET_WINDOW: &str = "02:00-03:00";
pub const DEFAULT_QUIET_STALE_SECS: i64 = 5400;

/// The note's settings.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LiveNoteSettings {
    pub enabled: bool,
    pub stale_secs: i64,
    /// Start (inclusive) and end (exclusive) of the quiet window, UTC.
    pub quiet_window: (NaiveTime, NaiveTime),
    pub quiet_stale_secs: i64,
}

impl Default for LiveNoteSettings {
    fn default() -> Self {
        Self {
            enabled: false,
            stale_secs: DEFAULT_STALE_SECS,
            // Pinned to DEFAULT_QUIET_WINDOW by a test.
            quiet_window: (
                NaiveTime::from_hms_opt(2, 0, 0).unwrap_or(NaiveTime::MIN),
                NaiveTime::from_hms_opt(3, 0, 0).unwrap_or(NaiveTime::MIN),
            ),
            quiet_stale_secs: DEFAULT_QUIET_STALE_SECS,
        }
    }
}

impl LiveNoteSettings {
    /// Reads the four variables. A malformed value stops the api at startup
    /// rather than quietly disabling the note.
    pub fn from_env() -> Result<Self> {
        let defaults = Self::default();
        Ok(Self {
            enabled: crate::data::trip_plan_live::env_bool(NOTE_ENV, false),
            stale_secs: secs_from_env(STALE_SECS_ENV, defaults.stale_secs)?,
            quiet_window: match std::env::var(QUIET_WINDOW_ENV) {
                Err(_) => defaults.quiet_window,
                Ok(raw) => parse_window(&raw).with_context(|| QUIET_WINDOW_ENV)?,
            },
            quiet_stale_secs: secs_from_env(QUIET_STALE_SECS_ENV, defaults.quiet_stale_secs)?,
        })
    }
}

fn secs_from_env(name: &str, default: i64) -> Result<i64> {
    let Ok(raw) = std::env::var(name) else {
        return Ok(default);
    };
    match raw.trim().parse::<i64>() {
        Ok(secs) if secs > 0 => Ok(secs),
        _ => bail!("{name}: {raw:?} is not a positive number of seconds"),
    }
}

/// `HH:MM-HH:MM`, start inclusive and end exclusive; equal ends are an error.
pub fn parse_window(raw: &str) -> Result<(NaiveTime, NaiveTime)> {
    let parse = |part: &str| {
        NaiveTime::parse_from_str(part.trim(), "%H:%M")
            .with_context(|| format!("{part:?} is not HH:MM"))
    };
    let Some((start, end)) = raw.split_once('-') else {
        bail!("{raw:?} is not HH:MM-HH:MM");
    };
    let (start, end) = (parse(start)?, parse(end)?);
    if start == end {
        bail!("{raw:?} is an empty window");
    }
    Ok((start, end))
}

fn in_window(window: (NaiveTime, NaiveTime), at: DateTime<Utc>) -> bool {
    let time = at.time().with_nanosecond(0).unwrap_or_else(|| at.time());
    let (start, end) = window;
    if start < end {
        start <= time && time < end
    } else {
        time >= start || time < end
    }
}

/// What the board says about its live times.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LiveData {
    pub available: bool,
    /// The marker time, when the note is on and there is one.
    pub as_of: Option<DateTime<Utc>>,
}

/// The decision. With the note off: available, nothing else. With it on, a
/// missing marker (Darwin never reported) is unavailable; otherwise the
/// marker's age must be within `stale_secs`, or within `quiet_stale_secs`
/// while `now` is inside the quiet window. A marker ahead of `now` is age
/// zero.
#[must_use]
pub fn decide(
    settings: &LiveNoteSettings,
    marker: Option<DateTime<Utc>>,
    now: DateTime<Utc>,
) -> LiveData {
    if !settings.enabled {
        return LiveData {
            available: true,
            as_of: None,
        };
    }
    let Some(marker) = marker else {
        return LiveData {
            available: false,
            as_of: None,
        };
    };
    let limit = if in_window(settings.quiet_window, now) {
        settings.quiet_stale_secs.max(settings.stale_secs)
    } else {
        settings.stale_secs
    };
    let age = (now - marker).num_seconds().max(0);
    LiveData {
        available: age <= limit,
        as_of: Some(marker),
    }
}

/// The Darwin marker: one primary-key read of `ingest_freshness`.
pub async fn darwin_marker(pool: &PgPool) -> Result<Option<DateTime<Utc>>> {
    Ok(
        sqlx::query_scalar("SELECT fetched_at FROM ingest_freshness WHERE source = $1")
            .bind(common::darwin::FRESHNESS_SOURCE)
            .fetch_optional(pool)
            .await?,
    )
}

/// [`decide`] over the stored marker; reads nothing when the note is off.
pub async fn live_data(
    pool: &PgPool,
    settings: &LiveNoteSettings,
    now: DateTime<Utc>,
) -> Result<LiveData> {
    let marker = if settings.enabled {
        darwin_marker(pool).await?
    } else {
        None
    };
    Ok(decide(settings, marker, now))
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;

    fn at(h: u32, m: u32) -> DateTime<Utc> {
        Utc.with_ymd_and_hms(2026, 12, 11, h, m, 0).unwrap()
    }

    fn on() -> LiveNoteSettings {
        LiveNoteSettings {
            enabled: true,
            ..LiveNoteSettings::default()
        }
    }

    #[test]
    fn off_is_always_available_with_nothing_else() {
        let off = LiveNoteSettings::default();
        for marker in [None, Some(at(1, 0))] {
            let live = decide(&off, marker, at(12, 0));
            assert!(live.available);
            assert_eq!(live.as_of, None);
        }
    }

    #[test]
    fn a_fresh_marker_is_available_and_a_stale_one_is_not() {
        let fresh = decide(&on(), Some(at(11, 50)), at(12, 0));
        assert!(fresh.available);
        assert_eq!(fresh.as_of, Some(at(11, 50)));
        // Exactly the limit is still available; one second more is not.
        assert!(decide(&on(), Some(at(11, 45)), at(12, 0)).available);
        let stale = decide(&on(), Some(at(11, 44)), at(12, 0));
        assert!(!stale.available);
        assert_eq!(stale.as_of, Some(at(11, 44)));
    }

    #[test]
    fn a_marker_ahead_of_the_clock_is_fresh() {
        assert!(decide(&on(), Some(at(12, 2)), at(12, 0)).available);
    }

    #[test]
    fn the_quiet_window_allows_the_longer_silence() {
        // 02:08 last message, 02:40 now: 32 minutes of normal silence.
        assert!(decide(&on(), Some(at(2, 8)), at(2, 40)).available);
        // 90 minutes is the limit inside the window; 100 is past it.
        assert!(decide(&on(), Some(at(1, 0)), at(2, 30)).available);
        assert!(!decide(&on(), Some(at(0, 50)), at(2, 30)).available);
        // The same 32 minutes outside the window is stale.
        assert!(!decide(&on(), Some(at(3, 8)), at(3, 40)).available);
        // The window starts at 02:00 and ends before 03:00.
        assert!(decide(&on(), Some(at(0, 31)), at(2, 0)).available);
        assert!(!decide(&on(), Some(at(1, 30)), at(3, 0)).available);
    }

    #[test]
    fn a_missing_marker_is_unavailable_when_on() {
        let live = decide(&on(), None, at(12, 0));
        assert!(!live.available);
        assert_eq!(live.as_of, None);
    }

    #[test]
    fn a_window_may_wrap_midnight() {
        let window = parse_window("23:30-00:30").unwrap();
        assert!(in_window(window, at(23, 45)));
        assert!(in_window(window, at(0, 10)));
        assert!(!in_window(window, at(12, 0)));
    }

    #[test]
    fn bad_windows_are_refused() {
        for bad in ["", "02:00", "02:00-02:00", "2am-3am", "25:00-03:00"] {
            assert!(parse_window(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn the_defaults_are_the_documented_ones() {
        let defaults = LiveNoteSettings::default();
        assert!(!defaults.enabled);
        assert_eq!(defaults.stale_secs, 900);
        assert_eq!(defaults.quiet_stale_secs, 5400);
        assert_eq!(
            parse_window(DEFAULT_QUIET_WINDOW).unwrap(),
            defaults.quiet_window
        );
    }
}
