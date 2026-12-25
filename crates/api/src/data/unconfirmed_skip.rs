//! A leg's stop that only the Darwin Push Port says the train will not call
//! at (distant-signal#480). The journey page marks it; no journey break, and
//! so no notification, comes from it. Those still need TRUST or a departure
//! board to agree, after which the leg carries the break and not this mark.
//!
//! A call Darwin moved to another time at the same TIPLOC is not marked: the
//! booked location is cancelled but the train still calls. Known limit: one
//! moved to another TIPLOC of the same station is marked, as nothing here
//! says which station a TIPLOC Darwin adds belongs to.
//!
//! Off unless [`UNCONFIRMED_SKIP_ENABLED_ENV`] is set.

use std::sync::atomic::{AtomicBool, Ordering};

use chrono::{DateTime, Duration, Utc};
use ds_store::darwin::DarwinCall;

use crate::data::journey::{JourneyStop, StopStatus};
use crate::data::pushport_platform::{find_call, same_visit};

/// The environment variable that turns the mark on.
pub const UNCONFIRMED_SKIP_ENABLED_ENV: &str = "JOURNEY_UNCONFIRMED_SKIP_ENABLED";

static ENABLED: AtomicBool = AtomicBool::new(false);

#[cfg(test)]
thread_local! {
    static ENABLED_FOR_TEST: std::cell::Cell<Option<bool>> = const { std::cell::Cell::new(None) };
}

/// Reads [`UNCONFIRMED_SKIP_ENABLED_ENV`] (default false) once, at startup,
/// and returns it.
pub fn init_from_env() -> bool {
    let enabled = crate::data::trip_plan_live::env_bool(UNCONFIRMED_SKIP_ENABLED_ENV, false);
    ENABLED.store(enabled, Ordering::Relaxed);
    enabled
}

/// Whether the mark is on ([`init_from_env`]).
pub fn enabled() -> bool {
    #[cfg(test)]
    if let Some(enabled) = ENABLED_FOR_TEST.with(std::cell::Cell::get) {
        return enabled;
    }
    ENABLED.load(Ordering::Relaxed)
}

/// Turns the mark on (or off) for this test thread until the guard is
/// dropped.
#[cfg(test)]
pub(crate) fn set_for_tests(enabled: bool) -> TestGuard {
    ENABLED_FOR_TEST.with(|cell| cell.set(Some(enabled)));
    TestGuard
}

#[cfg(test)]
pub(crate) struct TestGuard;

#[cfg(test)]
impl Drop for TestGuard {
    fn drop(&mut self) {
        ENABLED_FOR_TEST.with(|cell| cell.set(None));
    }
}

/// How long after a call was last expected the mark stops.
const WELL_PAST: Duration = Duration::hours(1);

/// Which of the leg's own two calls only the Push Port has cancelled, as
/// `(boarding, alighting)`. `stops` are the train's, with TRUST's reports,
/// cancellations and the departure boards already laid over them; `ends` are
/// the leg's two calls among them (`leg_visit::call_indices`).
pub(crate) fn judge(
    stops: &[JourneyStop],
    (board, alight): (usize, usize),
    darwin: &[DarwinCall],
    now: DateTime<Utc>,
) -> (bool, bool) {
    let only_darwin = |index: usize| {
        let stop = &stops[index];
        let Some(call) = find_call(stops, index, darwin).map(|found| &darwin[found]) else {
            return false;
        };
        call.is_cancelled
            // TRUST (or the board seen when the train was tracked) agrees.
            && stop.stop_status != StopStatus::Skipped
            && !stop.cancelled
            // The train was reported here: it did call.
            && stop.actual_arrival.is_none()
            && stop.actual_departure.is_none()
            // The departure board agrees, or has seen it running since.
            && !stop
                .board
                .as_ref()
                .is_some_and(|board| board.is_cancelled || board.observed_at > call.updated_at)
            && !moved(stops, index, darwin)
            && !well_past(stop, now)
    };
    (only_darwin(board), only_darwin(alight))
}

/// Whether Darwin still has the train calling at this call's TIPLOC, at a
/// time that is no other call's: the call was moved, not dropped.
fn moved(stops: &[JourneyStop], index: usize, darwin: &[DarwinCall]) -> bool {
    let tiploc = stops[index].tiploc.as_deref();
    let mut still_calls = darwin.iter().filter(|call| {
        // A pass time alone is not a call.
        let times = !call.wta.is_empty() || !call.wtd.is_empty();
        !call.is_cancelled && times && Some(call.tiploc.as_str()) == tiploc
    });
    let another_calls = |call: &DarwinCall| {
        stops.iter().enumerate().any(|(other, stop)| {
            other != index && stop.tiploc.as_deref() == tiploc && same_visit(stop, call)
        })
    };
    still_calls.any(|call| !another_calls(call))
}

/// Whether the train was due, and expected, at this call too long ago for a
/// warning about it to be of use.
fn well_past(stop: &JourneyStop, now: DateTime<Utc>) -> bool {
    [
        stop.timetable.scheduled_arrival(),
        stop.timetable.scheduled_departure(),
        stop.estimated_arrival,
        stop.estimated_departure,
    ]
    .into_iter()
    .flatten()
    .max()
    .is_some_and(|last| now - last > WELL_PAST)
}

#[cfg(test)]
mod tests {
    use ds_store::trains::types::StopBoard;
    use schedule_query::CallingPointKind;

    use super::*;
    use crate::data::booked_call::BookedCall;
    use crate::data::journey::test_support;
    use crate::data::leg_visit::{self, BoardingHint};
    use crate::data::trip_plan_darwin::test_support::call as darwin_call;

    fn at(minute: i64) -> DateTime<Utc> {
        "2026-12-01T00:00:00Z".parse::<DateTime<Utc>>().unwrap() + Duration::minutes(minute)
    }

    /// A call at `crs`, `minute` minutes into a December day.
    fn call(crs: &str, minute: i64) -> JourneyStop {
        let mut stop = test_support::stop(
            crs,
            &format!("{crs}TPL"),
            CallingPointKind::Intermediate,
            None,
        );
        stop.timetable.public_arrival = Some(at(minute));
        stop.timetable.public_departure = Some(at(minute));
        stop.timetable.working_minute_arrival = Some(at(minute));
        stop.timetable.working_minute_departure = Some(at(minute));
        stop
    }

    /// EUS 10:00, MKC 10:30, NMP 10:50, MKC 11:10.
    fn twice() -> Vec<JourneyStop> {
        vec![
            call("EUS", 600),
            call("MKC", 630),
            call("NMP", 650),
            call("MKC", 670),
        ]
    }

    fn cancelled(tiploc: &str, time: &str) -> DarwinCall {
        DarwinCall {
            is_cancelled: true,
            ..darwin_call(tiploc, time, time)
        }
    }

    /// EUS to NMP, judged mid-run.
    fn alighting(stops: &[JourneyStop], darwin: &[DarwinCall]) -> bool {
        judge(stops, (0, 2), darwin, at(610)).1
    }

    #[test]
    fn a_leg_picked_for_the_second_call_is_judged_there() {
        let stops = twice();
        let hint = BoardingHint {
            booked: BookedCall {
                departure: Some(at(600)),
                arrival: Some(at(670)),
            },
            ..BoardingHint::default()
        };
        let ends = leg_visit::call_indices(&stops, "EUS", "MKC", &hint).expect("calls");
        let served = leg_visit::leg_calls(&stops, "EUS", "MKC", &hint).expect("served");
        assert_eq!(ends, (0, 3));
        assert_eq!((served.board_stop, served.alight_stop), (0, 3));

        let later = [cancelled("MKCTPL", "11:10")];
        assert_eq!(judge(&stops, ends, &later, at(610)), (false, true));
        let earlier = [cancelled("MKCTPL", "10:30")];
        assert_eq!(judge(&stops, ends, &earlier, at(610)), (false, false));
    }

    #[test]
    fn anything_else_that_knows_about_the_call_ends_the_mark() {
        let darwin = [cancelled("NMPTPL", "10:50")];
        let stops = twice();
        assert!(alighting(&stops, &darwin));

        let changed = |change: fn(&mut JourneyStop)| {
            let mut stops = twice();
            change(&mut stops[2]);
            alighting(&stops, &darwin)
        };
        assert!(!changed(|stop| stop.stop_status = StopStatus::Skipped));
        assert!(!changed(|stop| stop.cancelled = true));
        assert!(!changed(|stop| stop.actual_arrival = Some(at(650))));
        // Expected late enough that the call is not yet well past.
        assert!(judge(&stops, (0, 2), &darwin, at(710)).1);
        assert!(!judge(&stops, (0, 2), &darwin, at(711)).1);
        let mut late = twice();
        late[2].estimated_arrival = Some(at(700));
        assert!(judge(&late, (0, 2), &darwin, at(711)).1);
    }

    #[test]
    fn a_board_row_newer_than_darwin_wins() {
        let darwin = [cancelled("NMPTPL", "10:50")];
        let seen = |observed_at: DateTime<Utc>| {
            let mut stops = twice();
            stops[2].board = Some(StopBoard {
                delay_reason: None,
                cancel_reason: None,
                is_cancelled: false,
                delay_minutes: Some(0),
                estimated: "On time".to_owned(),
                observed_at,
            });
            alighting(&stops, &darwin)
        };
        assert!(!seen(darwin[0].updated_at + Duration::minutes(1)));
        assert!(seen(darwin[0].updated_at - Duration::minutes(1)));
    }

    #[test]
    fn a_call_darwin_moved_is_not_marked() {
        let stops = twice();
        let moved = [
            cancelled("NMPTPL", "10:50"),
            darwin_call("NMPTPL", "10:55", "10:55"),
        ];
        assert!(!alighting(&stops, &moved));
        // The train's other call there is not this one moved.
        let other = [
            cancelled("MKCTPL", "11:10"),
            darwin_call("MKCTPL", "10:30", "10:30"),
        ];
        assert_eq!(judge(&stops, (0, 3), &other, at(610)), (false, true));
    }
}
