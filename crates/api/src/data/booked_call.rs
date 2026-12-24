//! The calls a passenger picked on a train leg
//! (`journey_legs.booked_departure`/`booked_arrival`,
//! Distant-Signal/distant-signal#501).
//!
//! A train can call twice at a leg's origin or destination. A client that
//! knows which calls were picked sends their timetabled times; [`check`]
//! finds those calls in the published timetable and gives back the times to
//! store. `leg_visit` then reads the leg at those calls before trying its own
//! rule.
//!
//! The stored times identify calls. They are the timetable's at the moment of
//! the pick, never live times, and nothing updates them:
//!
//! - the published calls at exactly those times are the ones meant
//!   ([`exact_calls`]). After a retiming the times are looked for in the calls
//!   stored when the train was first tracked, and the same calls in the
//!   published timetable are the ones. Else [`picked_calls`] takes the nearest
//!   call, only when it is close and clearly the one, and otherwise says
//!   nothing. `leg_visit` reads the pinned departure the same way;
//! - every write that gives a leg another train writes these columns too
//!   (`journeys::set_leg_train_subscription_locked`), and one that takes its
//!   train away clears them (`retention`). A service built before the columns
//!   existed does neither, so a leg can hold another train's times. The same
//!   test keeps most of those from being used.
//!
//! Accepted limit, while a service from before the columns still runs (a
//! rollout, or a rollback): it changes a leg's train, or picks the same train's
//! other call, and leaves the times stored before. When the new train calls
//! near those times they are read as its own, and the earlier call stays the
//! one picked. Nothing on the leg says that this happened, then or later. Only
//! a leg on a train that calls twice is read differently for it, and picking the
//! train again puts it right.
//!
//! **Clock changes.** A timetable holds wall-clock times. In the hour that
//! repeats when the clocks go back each has two readings, and always taking
//! the first puts a call at 01:10 GMT before the one at 01:50 BST.
//! [`call_times`] reads them in calling order instead. A client may send
//! either reading, so [`resolve`] compares wall-clock times. Times still out
//! of order are not stored: the database refuses an arrival before the
//! departure (`journey_legs_booked_call_check`).

use chrono::{DateTime, Duration, NaiveDate, Utc};
use common::zone::{LocalTime, london_naive, london_resolve};
use sqlx::PgPool;

use crate::data::journey::{self, JourneyStop};
use crate::data::leg_visit::clearly_nearest;

/// The furthest a stored time may be from a call it is read as.
const MAX_GAP: Duration = Duration::minutes(30);

/// The most a call's time may be before the one ahead of it in the calling
/// order without meaning that the clocks went back: a public time can be a
/// minute from the working one.
const ROUNDING: Duration = Duration::minutes(2);

/// The timetabled times of the calls picked: the departure at the leg's
/// origin and the arrival at its destination. Each `None` when not known.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct BookedCall {
    pub departure: Option<DateTime<Utc>>,
    pub arrival: Option<DateTime<Utc>>,
}

impl BookedCall {
    /// These two times, or neither when the arrival is before the departure.
    pub fn in_order(departure: Option<DateTime<Utc>>, arrival: Option<DateTime<Utc>>) -> Self {
        if departure.zip(arrival).is_some_and(|(dep, arr)| arr < dep) {
            return Self::default();
        }
        Self { departure, arrival }
    }

    pub fn is_empty(self) -> bool {
        self.departure.is_none() && self.arrival.is_none()
    }
}

/// One call's timetabled times (public, else working), in calling order.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct CallTimes {
    pub arrival: Option<DateTime<Utc>>,
    pub departure: Option<DateTime<Utc>>,
}

/// Every stop's times, read in calling order across the hour that repeats
/// when the clocks go back (module doc).
pub(crate) fn call_times(stops: &[JourneyStop]) -> Vec<CallTimes> {
    let mut previous: Option<DateTime<Utc>> = None;
    let mut read = |time: Option<DateTime<Utc>>| {
        let mut time = time?;
        if previous.is_some_and(|previous| previous - time >= ROUNDING)
            && let LocalTime::Ambiguous { latest, .. } = london_resolve(london_naive(time))
        {
            time = latest;
        }
        previous = previous.max(Some(time));
        Some(time)
    };
    stops
        .iter()
        .map(|stop| CallTimes {
            arrival: read(stop.timetable.scheduled_arrival()),
            departure: read(stop.timetable.scheduled_departure()),
        })
        .collect()
}

/// The one of `candidates` (indices into `times`) that `wanted` names: the
/// nearest, when it is within [`MAX_GAP`] and less than half as far away as
/// the next.
fn clearly(
    candidates: impl Iterator<Item = usize>,
    wanted: DateTime<Utc>,
    time: impl Fn(usize) -> Option<DateTime<Utc>>,
) -> Option<usize> {
    clearly_nearest(
        candidates
            .filter_map(|index| Some(((time(index)? - wanted).abs(), index)))
            .collect(),
    )
    .filter(|&index| time(index).is_some_and(|time| (time - wanted).abs() <= MAX_GAP))
}

/// The calls that leave and arrive at `booked`'s own minutes, as `(board,
/// alight)`: of `boards` and `destinations`, both indices into `stops`. `None`
/// when nothing is stored, or not every stored time is one of these calls',
/// in order.
pub(crate) fn exact_calls(
    stops: &[JourneyStop],
    boards: &[usize],
    destinations: &[usize],
    booked: BookedCall,
) -> Option<(Option<usize>, Option<usize>)> {
    if booked.is_empty() {
        return None;
    }
    let times = call_times(stops);
    let same = |time: Option<DateTime<Utc>>, wanted: DateTime<Utc>| {
        time.is_some_and(|time| (time - wanted).abs() < Duration::minutes(1))
    };
    let board = match booked.departure {
        Some(wanted) => Some(
            boards
                .iter()
                .copied()
                .find(|&index| same(times[index].departure, wanted))?,
        ),
        None => None,
    };
    let alight = match booked.arrival {
        Some(wanted) => Some(destinations.iter().copied().find(|&index| {
            board.is_none_or(|board| index > board) && same(times[index].arrival, wanted)
        })?),
        None => None,
    };
    Some((board, alight))
}

/// The calls `booked` names, as `(board, alight)`: of `boards` and
/// `destinations`, both indices into `stops`. A side with no stored time is
/// `None`. `None` altogether when there is nothing stored, or a stored time
/// is not clearly one of these calls, in order.
pub(crate) fn picked_calls(
    stops: &[JourneyStop],
    boards: &[usize],
    destinations: &[usize],
    booked: BookedCall,
) -> Option<(Option<usize>, Option<usize>)> {
    if booked.is_empty() {
        return None;
    }
    let times = call_times(stops);
    let board = match booked.departure {
        Some(wanted) => Some(clearly(boards.iter().copied(), wanted, |index| {
            times[index].departure
        })?),
        None => None,
    };
    let alight = match booked.arrival {
        Some(wanted) => {
            let after = board.or_else(|| boards.first().copied())?;
            let later = destinations.iter().copied().filter(|&index| index > after);
            Some(clearly(later, wanted, |index| times[index].arrival)?)
        }
        None => None,
    };
    Some((board, alight))
}

/// Whether a client's time is this call's: the same minute on the London
/// clock as its public or working time.
fn same_minute(asked: DateTime<Utc>, times: [Option<DateTime<Utc>>; 2]) -> bool {
    times
        .into_iter()
        .flatten()
        .any(|time| (london_naive(time) - london_naive(asked)).abs() < Duration::minutes(1))
}

/// The times to store for the calls `asked` names on a train with these
/// stops, from one of the stations `origins` to one of `destinations`. `None`
/// when the train makes no such calls in that order, or does not let
/// passengers on or off there. Empty when the timetable's own times are out
/// of order.
fn resolve(
    stops: &[JourneyStop],
    origins: &[String],
    destinations: &[String],
    asked: BookedCall,
) -> Option<BookedCall> {
    let at = |stop: &JourneyStop, codes: &[String]| {
        !stop.timetable.passing_point
            && stop
                .crs
                .as_deref()
                .is_some_and(|crs| codes.iter().any(|code| code.eq_ignore_ascii_case(crs)))
    };
    let boards = |stop: &JourneyStop| {
        let timetable = &stop.timetable;
        at(stop, origins)
            && timetable.can_board
            && asked.departure.is_none_or(|asked| {
                same_minute(
                    asked,
                    [
                        timetable.public_departure,
                        timetable.working_minute_departure,
                    ],
                )
            })
    };
    let alights = |stop: &JourneyStop| {
        let timetable = &stop.timetable;
        at(stop, destinations)
            && timetable.can_alight
            && asked.arrival.is_none_or(|asked| {
                same_minute(
                    asked,
                    [timetable.public_arrival, timetable.working_minute_arrival],
                )
            })
    };
    let (board, alight) = (0..stops.len())
        .filter(|&index| boards(&stops[index]))
        .find_map(|board| {
            let alight = (board + 1..stops.len()).find(|&index| alights(&stops[index]))?;
            Some((board, alight))
        })?;
    let times = call_times(stops);
    Some(BookedCall::in_order(
        asked.departure.and(times[board].departure),
        asked.arrival.and(times[alight].arrival),
    ))
}

/// Why the calls a client named were refused.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Refused {
    pub code: &'static str,
    pub message: String,
}

/// The times to store for the calls `asked` names on train `train_uid` on
/// `service_date`, from `origin` to `destination`, or why they are refused.
/// Nothing is stored for a train with no published timetable, which nothing
/// can be checked against (as `leg_validation` passes one).
pub(crate) async fn check(
    pool: &PgPool,
    train_uid: &str,
    service_date: NaiveDate,
    (origin, destination): (Option<&str>, Option<&str>),
    asked: BookedCall,
) -> anyhow::Result<Result<BookedCall, Refused>> {
    if asked.is_empty() {
        return Ok(Ok(asked));
    }
    let (Some(origin), Some(destination)) = (origin, destination) else {
        return Ok(Err(Refused {
            code: "booked_call_needs_stations",
            message: "A leg with booked times needs an origin and a destination.".to_string(),
        }));
    };
    let stops = journey::published_stops(pool, train_uid, service_date).await?;
    if stops.is_empty() {
        return Ok(Ok(BookedCall::default()));
    }
    // A station group's code covers its members, as in `leg_validation`.
    let groups =
        crate::data::trip_planning::station_groups_enabled().then(crate::data::crs_groups::current);
    let codes = |crs: &str| {
        let crs = crs.trim().to_ascii_uppercase();
        match groups.as_deref() {
            Some(groups) => groups.expand(&crs),
            None => vec![crs],
        }
    };
    Ok(
        resolve(&stops, &codes(origin), &codes(destination), asked).ok_or_else(|| Refused {
            code: "train_does_not_call_then",
            message: format!(
                "Train {train_uid} doesn't make those stops at those times on {}.",
                service_date.format("%-d %b %Y")
            ),
        }),
    )
}

#[cfg(test)]
mod tests {
    use chrono::NaiveDateTime;
    use schedule_query::CallingPointKind;

    use super::*;

    fn utc(at: &str) -> DateTime<Utc> {
        at.parse().unwrap()
    }

    /// A stop at `crs` with these London times on the wall, read as the
    /// timetable reads them.
    fn stop(crs: &str, arrival: Option<&str>, departure: Option<&str>) -> JourneyStop {
        let read = |at: Option<&str>| {
            crate::data::eta_blend::london_to_utc(
                NaiveDateTime::parse_from_str(at?, "%Y-%m-%d %H:%M").unwrap(),
            )
        };
        let mut stop = journey::test_support::stop(
            crs,
            &format!("{crs}TPL"),
            CallingPointKind::Intermediate,
            None,
        );
        stop.timetable.public_arrival = read(arrival);
        stop.timetable.working_minute_arrival = read(arrival);
        stop.timetable.public_departure = read(departure);
        stop.timetable.working_minute_departure = read(departure);
        stop.timetable.can_alight = arrival.is_some();
        stop.timetable.can_board = departure.is_some();
        stop
    }

    fn booked(departure: Option<&str>, arrival: Option<&str>) -> BookedCall {
        BookedCall {
            departure: departure.map(utc),
            arrival: arrival.map(utc),
        }
    }

    fn asks(
        stops: &[JourneyStop],
        from: &str,
        to: &str,
        departure: Option<&str>,
        arrival: Option<&str>,
    ) -> Option<BookedCall> {
        resolve(
            stops,
            &[from.to_string()],
            &[to.to_string()],
            booked(departure, arrival),
        )
    }

    /// MKC 10:30, NMP 10:50, MKC 11:10, STA 11:40, MKC 12:10.
    fn loops() -> Vec<JourneyStop> {
        vec![
            stop("MKC", None, Some("2026-12-01 10:30")),
            stop("NMP", Some("2026-12-01 10:49"), Some("2026-12-01 10:50")),
            stop("MKC", Some("2026-12-01 11:09"), Some("2026-12-01 11:10")),
            stop("STA", Some("2026-12-01 11:40"), Some("2026-12-01 11:41")),
            stop("MKC", Some("2026-12-01 12:10"), None),
        ]
    }

    #[test]
    fn the_times_asked_for_must_be_calls_of_the_train_in_order() {
        let stops = loops();
        let later = (Some("2026-12-01T11:10:00Z"), Some("2026-12-01T11:40:00Z"));
        assert_eq!(
            asks(&stops, "MKC", "STA", later.0, later.1),
            Some(booked(later.0, later.1))
        );
        // Either time alone.
        assert_eq!(
            asks(&stops, "MKC", "STA", later.0, None),
            Some(booked(later.0, None))
        );
        assert_eq!(
            asks(&stops, "NMP", "MKC", None, Some("2026-12-01T12:10:00Z")),
            Some(booked(None, Some("2026-12-01T12:10:00Z")))
        );
        // No such call; the wrong station; arriving before leaving; only
        // passes through; no boarding there.
        assert_eq!(
            asks(&stops, "MKC", "STA", Some("2026-12-01T10:45:00Z"), None),
            None
        );
        assert_eq!(
            asks(&stops, "NMP", "STA", Some("2026-12-01T11:10:00Z"), None),
            None
        );
        assert_eq!(
            asks(
                &stops,
                "STA",
                "MKC",
                Some("2026-12-01T11:41:00Z"),
                Some("2026-12-01T11:09:00Z")
            ),
            None
        );
        let mut through = loops();
        through[2].timetable.passing_point = true;
        assert_eq!(asks(&through, "MKC", "STA", later.0, None), None);
        let mut set_down = loops();
        set_down[2].timetable.can_board = false;
        assert_eq!(asks(&set_down, "MKC", "STA", later.0, None), None);
    }

    /// 25 October 2026, 02:00 BST back to 01:00 GMT: away at 01:50 BST,
    /// there at 01:10 GMT.
    #[test]
    fn the_repeated_hour_is_read_in_calling_order() {
        let stops = vec![
            stop("AAA", None, Some("2026-10-25 00:40")),
            stop("BBB", Some("2026-10-25 01:49"), Some("2026-10-25 01:50")),
            stop("CCC", Some("2026-10-25 01:10"), Some("2026-10-25 01:11")),
            stop("DDD", Some("2026-10-25 02:05"), None),
        ];
        let times = call_times(&stops);
        assert_eq!(times[1].departure, Some(utc("2026-10-25T00:50:00Z")));
        assert_eq!(times[2].arrival, Some(utc("2026-10-25T01:10:00Z")));
        assert_eq!(times[2].departure, Some(utc("2026-10-25T01:11:00Z")));
        assert_eq!(times[3].arrival, Some(utc("2026-10-25T02:05:00Z")));
        // Whichever reading of either time the client sends.
        let want = booked(Some("2026-10-25T00:50:00Z"), Some("2026-10-25T01:10:00Z"));
        for departure in ["2026-10-25T00:50:00Z", "2026-10-25T01:50:00Z"] {
            for arrival in ["2026-10-25T00:10:00Z", "2026-10-25T01:10:00Z"] {
                assert_eq!(
                    asks(&stops, "BBB", "CCC", Some(departure), Some(arrival)),
                    Some(want),
                    "{departure} {arrival}"
                );
            }
        }
        assert_eq!(
            picked_calls(&stops, &[1], &[2], want),
            Some((Some(1), Some(2)))
        );
    }

    /// 29 March 2026, 01:00 GMT on to 02:00 BST.
    #[test]
    fn a_leg_over_the_skipped_hour_is_stored_in_order() {
        let stops = vec![
            stop("AAA", None, Some("2026-03-29 00:50")),
            stop("BBB", Some("2026-03-29 02:10"), None),
        ];
        assert_eq!(
            asks(
                &stops,
                "AAA",
                "BBB",
                Some("2026-03-29T00:50:00Z"),
                Some("2026-03-29T01:10:00Z")
            ),
            Some(booked(
                Some("2026-03-29T00:50:00Z"),
                Some("2026-03-29T01:10:00Z")
            ))
        );
    }

    #[test]
    fn times_that_stay_out_of_order_are_not_stored() {
        // Not a clock change: a timetable whose times run backwards.
        let stops = vec![
            stop("AAA", None, Some("2026-12-01 10:30")),
            stop("BBB", Some("2026-12-01 10:10"), None),
        ];
        assert_eq!(
            asks(
                &stops,
                "AAA",
                "BBB",
                Some("2026-12-01T10:30:00Z"),
                Some("2026-12-01T10:10:00Z")
            ),
            Some(BookedCall::default())
        );
    }

    #[test]
    fn a_stored_time_is_read_only_as_a_call_it_is_clearly() {
        let stops = loops();
        let read =
            |departure, arrival| picked_calls(&stops, &[0, 2], &[3], booked(departure, arrival));
        assert_eq!(read(None, None), None);
        assert_eq!(
            read(Some("2026-12-01T11:10:00Z"), None),
            Some((Some(2), None))
        );
        // Retimed by a few minutes since.
        assert_eq!(
            read(Some("2026-12-01T11:04:00Z"), Some("2026-12-01T11:35:00Z")),
            Some((Some(2), Some(3)))
        );
        // Between the two calls; or another train's times, hours away, or
        // near only one of the leg's two calls.
        assert_eq!(read(Some("2026-12-01T10:52:00Z"), None), None);
        assert_eq!(read(Some("2026-12-01T15:10:00Z"), None), None);
        assert_eq!(
            read(Some("2026-12-01T11:10:00Z"), Some("2026-12-01T13:40:00Z")),
            None
        );
    }
}
