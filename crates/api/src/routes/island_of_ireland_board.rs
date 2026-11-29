//! Board times as instants for `routes::island_of_ireland`: the feed's
//! `HH:MM` strings are Irish local time with no date, so each is read
//! against the sample's `polled_at` (what the board was showing then).

use chrono::{DateTime, Duration, NaiveTime, SecondsFormat, Utc};
use common::island_of_ireland::IslandOfIrelandNetwork;
use common::zone::{LocalTime, Zone};

/// How far from `polled_at` a board time may sit and still be read as that
/// day's: the boards look an hour or two ahead (plus delay), so a reading
/// half a day away is a time that does not exist today (a skipped hour).
const WINDOW_HOURS: i64 = 12;

/// The wall clock a sample's `HH:MM` strings are read in.
#[derive(Debug, Clone, Copy)]
pub(crate) struct BoardClock {
    zone: Zone,
    polled_at: DateTime<Utc>,
}

impl BoardClock {
    /// Both networks keep local time with the same clock changes (the
    /// Republic as Europe/Dublin, Northern Ireland as Europe/London).
    pub(crate) fn new(network: IslandOfIrelandNetwork, polled_at: DateTime<Utc>) -> Self {
        let zone = match network {
            IslandOfIrelandNetwork::RepublicOfIreland => Zone::DUBLIN,
            IslandOfIrelandNetwork::NorthernIreland => Zone::LONDON,
        };
        Self { zone, polled_at }
    }

    /// The instant the board's `raw` time means: the reading of that wall
    /// time on the day before, of or after `polled_at`'s local date that is
    /// nearest `polled_at`, so a train due just after midnight on a board
    /// polled before it is the next day's, and one due just before on a
    /// board polled after is the previous day's. A repeated time (the
    /// autumn clock change) reads as whichever of its two instants is
    /// nearer; a skipped one, and the feed's `00:00` for "no time" (also
    /// blank or malformed values), have no instant.
    pub(crate) fn instant(&self, raw: Option<&str>) -> Option<DateTime<Utc>> {
        let time = NaiveTime::parse_from_str(raw?.trim(), "%H:%M").ok()?;
        if time == NaiveTime::MIN {
            return None;
        }
        let today = self.zone.date(self.polled_at);
        let window = Duration::hours(WINDOW_HOURS);
        [-1, 0, 1]
            .into_iter()
            .filter_map(|days| today.checked_add_signed(Duration::days(days)))
            .flat_map(|date| match self.zone.resolve(date.and_time(time)) {
                LocalTime::Single(at) => [Some(at), None],
                LocalTime::Ambiguous { earliest, latest } => [Some(earliest), Some(latest)],
                LocalTime::Gap => [None, None],
            })
            .flatten()
            .map(|at| ((at - self.polled_at).abs(), at))
            .filter(|(distance, _)| *distance <= window)
            .min_by_key(|(distance, _)| *distance)
            .map(|(_, at)| at)
    }

    /// `instant` as RFC 3339 with the zone's offset at that instant
    /// (`2026-11-29T23:58:00+00:00`).
    pub(crate) fn rfc3339(&self, at: DateTime<Utc>) -> String {
        self.zone
            .local(at)
            .to_rfc3339_opts(SecondsFormat::Secs, false)
    }

    /// `instant`, formatted.
    pub(crate) fn instant_string(&self, raw: Option<&str>) -> Option<String> {
        self.instant(raw).map(|at| self.rfc3339(at))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn clock(network: IslandOfIrelandNetwork, polled: &str) -> BoardClock {
        BoardClock::new(network, polled.parse().unwrap())
    }

    fn roi(polled: &str) -> BoardClock {
        clock(IslandOfIrelandNetwork::RepublicOfIreland, polled)
    }

    #[test]
    fn a_winter_time_has_a_zero_offset() {
        assert_eq!(
            roi("2026-11-29T10:00:00Z").instant_string(Some("10:30")),
            Some("2026-11-29T10:30:00+00:00".to_string())
        );
    }

    #[test]
    fn a_summer_time_has_the_summer_offset_in_both_networks() {
        for network in [
            IslandOfIrelandNetwork::RepublicOfIreland,
            IslandOfIrelandNetwork::NorthernIreland,
        ] {
            assert_eq!(
                clock(network, "2026-07-01T09:00:00Z").instant_string(Some("10:30")),
                Some("2026-07-01T10:30:00+01:00".to_string())
            );
        }
    }

    #[test]
    fn a_time_just_after_midnight_on_an_earlier_board_is_the_next_day() {
        assert_eq!(
            roi("2026-11-29T23:50:00Z").instant_string(Some("00:05")),
            Some("2026-11-30T00:05:00+00:00".to_string())
        );
        // 23:50 in Ireland in summer is 22:50 UTC.
        assert_eq!(
            roi("2026-07-01T22:50:00Z").instant_string(Some("00:10")),
            Some("2026-07-02T00:10:00+01:00".to_string())
        );
    }

    #[test]
    fn a_time_just_before_midnight_on_a_later_board_is_the_day_before() {
        assert_eq!(
            roi("2026-11-30T00:05:00Z").instant_string(Some("23:58")),
            Some("2026-11-29T23:58:00+00:00".to_string())
        );
    }

    #[test]
    fn the_feeds_midnight_and_unreadable_times_have_no_instant() {
        let clock = roi("2026-11-29T10:00:00Z");
        for raw in [Some("00:00"), Some(""), Some("soon"), Some("25:00"), None] {
            assert_eq!(clock.instant(raw), None, "{raw:?}");
        }
        assert_eq!(
            clock.instant_string(Some(" 10:30 ")),
            Some("2026-11-29T10:30:00+00:00".to_string())
        );
    }

    #[test]
    fn the_spring_clock_change_skips_an_hour() {
        // The clocks go forward at 01:00 UTC on 2026-03-29: 01:00 becomes 02:00.
        let before = roi("2026-03-28T23:50:00Z");
        assert_eq!(
            before.instant_string(Some("00:30")),
            Some("2026-03-29T00:30:00+00:00".to_string())
        );
        assert_eq!(
            before.instant_string(Some("02:10")),
            Some("2026-03-29T02:10:00+01:00".to_string())
        );
        // 01:30 never happens that night.
        assert_eq!(before.instant_string(Some("01:30")), None);
        // A board polled after the change reads the same wall time with the new offset.
        assert_eq!(
            roi("2026-03-29T01:20:00Z").instant_string(Some("02:45")),
            Some("2026-03-29T02:45:00+01:00".to_string())
        );
    }

    #[test]
    fn the_autumn_clock_change_repeats_an_hour_and_reads_the_nearer() {
        // The clocks go back at 01:00 UTC on 2026-10-25: 01:30 happens at
        // 00:30 UTC (+01:00) and again at 01:30 UTC (+00:00).
        assert_eq!(
            roi("2026-10-25T00:20:00Z").instant_string(Some("01:45")),
            Some("2026-10-25T01:45:00+01:00".to_string())
        );
        assert_eq!(
            roi("2026-10-25T01:20:00Z").instant_string(Some("01:45")),
            Some("2026-10-25T01:45:00+00:00".to_string())
        );
        // After the repeat, a wall time reads in winter time.
        assert_eq!(
            roi("2026-10-25T01:20:00Z").instant_string(Some("02:15")),
            Some("2026-10-25T02:15:00+00:00".to_string())
        );
    }
}
