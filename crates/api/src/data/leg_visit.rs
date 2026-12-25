//! Which call a train leg boards at and which one it ends at, on a train
//! that calls twice at either station (Distant-Signal/distant-signal#421).
//!
//! A leg may store the calls the passenger picked (`data::booked_call`).
//! When each stored time is clearly one of the train's calls now, those are
//! the leg's calls. Otherwise (nothing stored, another train's times, a big
//! retiming) they are chosen by one rule ([`choose`]), from the train's own
//! timetable:
//!
//! - boarding: the only call at the origin inside the leg's stored
//!   departure window; else the one the subscription's scheduled departure
//!   names; else the first call, inside the window when any is, that
//!   passengers can board at;
//! - alighting: the first call at the destination after that where
//!   passengers can get off, else the first one after it.
//!
//! A window that holds one call beats the scheduled departure because the two
//! can disagree: a train tracked by its number is pinned at its own start,
//! not at the traveller's stop, while the window is the traveller's own
//! search. When the window holds several calls the scheduled departure is
//! looked for among those first; when it names none of them, or the window
//! holds none, among all the calls.
//!
//! That departure is a time from the timetable as it was when the train was
//! picked, and a retiming never updates it. It means, in order:
//!
//! - the published call at exactly that minute;
//! - the call in the same place among the train's calls there as the one at
//!   that minute in the calls stored when the train was first tracked
//!   ([`BoardingHint::pinned_in`]), when there are as many now as then;
//! - the published call clearly nearest to it.
//!
//! The calls a leg stores as picked (`booked_call`) are found the same way,
//! departure and arrival together.
//!
//! Everything about the leg's end then comes from that one call
//! ([`LegVisit`]): the evidence of arrival, the delay (against that call's
//! own public time), the Delay Repay outcome, the recorded outcome, and
//! (`journey_feasibility`) the times a connection is judged on. A report at
//! another call to the same station is never the leg's arrival, whether the
//! chosen call was reported or not, and when the train did not make the
//! chosen call a later one does not stand in for it.
//!
//! No timetable, no choice: a train with no stored calling points, or a leg
//! whose stations are not both among them in order, keeps the rule in
//! `leg_arrival` (the latest report since boarding). So does every train
//! that calls once at each station, where the two rules agree.
//!
//! The calls are the published timetable's where it is still held, else the
//! ones stored when the train was first tracked: a retiming since then would
//! otherwise put a report on the wrong call. On a station called at twice a
//! report belongs to the call booked clearly nearest its own planned time
//! ([`place`]); one that could be either's is nobody's, so nothing is claimed
//! from it.
//!
//! The journey page's stops are the stored ones first, so after a retiming
//! its connections would be timed at calls chosen from other times. They take
//! the calls chosen here instead ([`BoardingHint::chosen`]).
//!
//! Accepted limit: when a train is retimed by exactly the time between its
//! two calls, its first call now leaves at the minute the second one did, and
//! a pin on the second is read as the first. The times alone cannot tell this
//! from a train whose first call was dropped and another added, which is why
//! the exact minute comes first.
//!
//! Also accepted: a call the train did make can still be read as missed
//! ([`LegVisit::missed`]) when
//!
//! - the skipped stations list is out of date (it is never cleared), the
//!   first call was reinstated but not reported, every other call there was,
//!   and the Push Port has no answer;
//! - the train calls once at the destination, and twice at the origin, and
//!   that one call was reinstated but not reported;
//! - TRUST reports a pass there that the timetable does not have.

use std::collections::HashMap;

use chrono::{DateTime, Duration, NaiveDate, NaiveTime, Utc};
use common::public_delay::{
    CallMovement, MovementKind, Reported, ScheduledSide, delay_at_stop, reported_delay,
};
use serde::Serialize;
use sqlx::PgPool;

use crate::data::boarding_departure::BoardingDeparture;
use crate::data::booked_call::{self, BookedCall};
use crate::data::journey::{self, HeldCalls, JourneyStop, TrainCalls};
use crate::data::leg_arrival::{Evidence, EvidenceQuery};
use crate::data::queries::MovementEventRow;
use crate::data::stop_delay::{StopDelay, StopDelayTarget};

/// What is stored about where a leg boards, besides the station.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct BoardingHint {
    /// The leg's own service date and departure window
    /// (`journey_legs.depart_after`/`depart_before`), London times.
    pub service_date: Option<NaiveDate>,
    pub depart_after: Option<NaiveTime>,
    pub depart_before: Option<NaiveTime>,
    /// The subscription's scheduled departure, when the leg boards at its
    /// pin origin.
    pub pin_departure: Option<DateTime<Utc>>,
    /// The calls picked, when the leg stores them. They beat everything above.
    pub booked: BookedCall,
    /// The call at the origin that `pin_departure` was found to be
    /// ([`Self::pinned_in`]).
    pub pin_call: Option<Nth>,
    /// The calls that `booked` was found to be ([`Self::pinned_in`]).
    pub picked: Option<(Option<Nth>, Option<Nth>)>,
    /// The leg's calls, when they are already chosen: they are used as they
    /// are on stops with the same number of calls at both stations.
    pub chosen: Option<ChosenCalls>,
}

/// One of a train's calls at a station, by its place among them, so it can be
/// found in another copy of the timetable.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Nth {
    /// From 0.
    pub(crate) index: usize,
    /// How many calls the train makes there.
    pub(crate) of: usize,
}

impl Nth {
    fn new(calls: &[usize], stop: usize) -> Option<Self> {
        Some(Self {
            index: calls.iter().position(|&call| call == stop)?,
            of: calls.len(),
        })
    }

    /// The same call in another timetable's `calls` there; `None` when it
    /// makes more or fewer.
    fn find(self, calls: &[usize]) -> Option<usize> {
        (calls.len() == self.of)
            .then(|| calls.get(self.index).copied())
            .flatten()
    }
}

/// The calls a leg boards and ends at, to find in another timetable.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ChosenCalls {
    pub(crate) board: Nth,
    pub(crate) alight: Nth,
}

impl BoardingHint {
    /// This hint with `pin_departure` and `booked` looked for in `stored`, the
    /// calls held when the train was first tracked, by their exact minutes.
    fn pinned_in(self, stored: &[JourneyStop], origin: &str, destination: &str) -> Self {
        let calls = calls_at(stored, origin);
        let pin_call = self.pin_departure.and_then(|pin| {
            let call = calls.iter().copied().find(|&index| {
                departure_gap(&stored[index], pin).is_some_and(|gap| gap < Duration::minutes(1))
            })?;
            Nth::new(&calls, call)
        });
        let ends = calls_at(stored, destination);
        let picked =
            booked_call::exact_calls(stored, &calls, &ends, self.booked).map(|(board, alight)| {
                (
                    board.and_then(|board| Nth::new(&calls, board)),
                    alight.and_then(|alight| Nth::new(&ends, alight)),
                )
            });
        Self {
            pin_call,
            picked,
            ..self
        }
    }

    fn has_window(&self) -> bool {
        self.depart_after.is_some() || self.depart_before.is_some()
    }

    /// Whether a departure is inside the window, bounded as the picker
    /// bounds it: a bound is on the service date itself, so a departure
    /// after its midnight passes any `depart_after` and no `depart_before`.
    fn in_window(&self, departure: DateTime<Utc>) -> bool {
        let local = common::zone::london_naive(departure);
        let later_day = self.service_date.is_some_and(|date| local.date() > date);
        self.depart_after
            .is_none_or(|after| later_day || local.time() >= after)
            && self
                .depart_before
                .is_none_or(|before| !later_day && local.time() <= before)
    }
}

/// The indices of the two calls a leg boards and ends at: the only ones, on a
/// train that calls once at each station, else [`choose`]'s. `None` when the
/// train does not call at both in order.
pub(crate) fn call_indices(
    stops: &[JourneyStop],
    origin: &str,
    destination: &str,
    hint: &BoardingHint,
) -> Option<(usize, usize)> {
    if let Some(Choice { board, alight }) = choose(stops, origin, destination, hint) {
        return Some((board, alight));
    }
    let origins = calls_at(stops, origin);
    let destinations = calls_at(stops, destination);
    let (&[board], &[alight]) = (origins.as_slice(), destinations.as_slice()) else {
        return None;
    };
    (board < alight).then_some((board, alight))
}

/// The calls a leg boards and ends at: indices into the train's stops.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Choice {
    pub board: usize,
    pub alight: usize,
}

fn at(stop: &JourneyStop, crs: &str) -> bool {
    stop.crs
        .as_deref()
        .is_some_and(|have| have.eq_ignore_ascii_case(crs.trim()))
}

/// The calls at `crs`, in order; a passing point is not a call.
fn calls_at(stops: &[JourneyStop], crs: &str) -> Vec<usize> {
    stops
        .iter()
        .enumerate()
        .filter(|(_, stop)| !stop.timetable.passing_point && at(stop, crs))
        .map(|(index, _)| index)
        .collect()
}

/// How far a time is from a call's departure, public or working, whichever is
/// nearer.
fn departure_gap(stop: &JourneyStop, time: DateTime<Utc>) -> Option<Duration> {
    [
        stop.timetable.public_departure,
        stop.timetable.working_minute_departure,
    ]
    .into_iter()
    .flatten()
    .map(|departure| (departure - time).abs())
    .min()
}

/// The nearest of `gaps`, when it is less than half as far away as the next.
pub(crate) fn clearly_nearest(mut gaps: Vec<(Duration, usize)>) -> Option<usize> {
    gaps.sort_unstable();
    match gaps.as_slice() {
        [(_, only)] => Some(*only),
        [(nearest, index), (next, _), ..] if *nearest * 2 < *next => Some(*index),
        _ => None,
    }
}

/// The calls of a leg, and what they were found from ([`read_calls`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct ReadCalls {
    pub choice: Choice,
    /// The times stored as picked name them (`data::booked_call`), rather than
    /// the rule for a leg with none.
    pub picked: bool,
    /// The timetabled departure and arrival they have now.
    pub times: BookedCall,
}

/// [`choose`] for a train's own calls as they are held, the way [`read`] and
/// the journey page choose them.
pub(crate) fn read_calls(
    held: &HeldCalls,
    origin: &str,
    destination: &str,
    hint: BoardingHint,
) -> Option<ReadCalls> {
    let hint = hint.pinned_in(&held.stored, origin, destination);
    let (choice, picked) = choose_from(&held.stops, origin, destination, &hint)?;
    let times = booked_call::call_times(&held.stops);
    Some(ReadCalls {
        choice,
        picked,
        times: BookedCall {
            departure: times[choice.board].departure,
            arrival: times[choice.alight].arrival,
        },
    })
}

/// Whether the train's call where a leg ends is cancelled
/// ([`JourneyStop`]'s `cancelled`): the call `chosen` names, else every one it
/// makes at `destination`. `false` when it makes none there.
pub(crate) fn alight_cancelled(
    stops: &[JourneyStop],
    destination: &str,
    chosen: Option<ChosenCalls>,
) -> bool {
    let calls = calls_at(stops, destination);
    match chosen.and_then(|chosen| chosen.alight.find(&calls)) {
        Some(call) => stops[call].cancelled,
        None => !calls.is_empty() && calls.iter().all(|&call| stops[call].cancelled),
    }
}

/// The timetabled departure and arrival of a leg on a train that calls once at
/// each of its stations, which [`read_calls`] has nothing to choose for.
/// `None` unless `booked` names those calls to the minute.
pub(crate) fn only_calls(
    stops: &[JourneyStop],
    origin: &str,
    destination: &str,
    booked: BookedCall,
) -> Option<BookedCall> {
    let (origins, destinations) = (calls_at(stops, origin), calls_at(stops, destination));
    let (&[board], &[alight]) = (origins.as_slice(), destinations.as_slice()) else {
        return None;
    };
    booked_call::exact_calls(stops, &origins, &destinations, booked)?;
    let times = booked_call::call_times(stops);
    (board < alight).then(|| BookedCall {
        departure: times[board].departure,
        arrival: times[alight].arrival,
    })
}

/// The module doc's rule. `None` when the train calls once at each station
/// (nothing to choose), or not at both in order.
pub(crate) fn choose(
    stops: &[JourneyStop],
    origin: &str,
    destination: &str,
    hint: &BoardingHint,
) -> Option<Choice> {
    choose_from(stops, origin, destination, hint).map(|(choice, _)| choice)
}

/// [`choose`], and whether the calls stored as picked were found.
fn choose_from(
    stops: &[JourneyStop],
    origin: &str,
    destination: &str,
    hint: &BoardingHint,
) -> Option<(Choice, bool)> {
    let origins = calls_at(stops, origin);
    let destinations = calls_at(stops, destination);
    if origins.len() < 2 && destinations.len() < 2 {
        return None;
    }
    if let Some(chosen) = hint.chosen
        && let Some(board) = chosen.board.find(&origins)
        && let Some(alight) = chosen.alight.find(&destinations)
        && board < alight
    {
        return Some((Choice { board, alight }, false));
    }
    let pin_call = hint.pin_call.and_then(|call| call.find(&origins));
    // Every one of them has to be found here.
    let picked_before = hint.picked.and_then(|(board, alight)| {
        let find = |call: Option<Nth>, calls: &[usize]| match call {
            Some(call) => call.find(calls).map(Some),
            None => Some(None),
        };
        Some((find(board, &origins)?, find(alight, &destinations)?))
    });
    let alight_after = |board: usize| {
        let mut later = destinations.iter().copied().filter(|&index| index > board);
        let first = later.clone().next();
        later
            .find(|&index| stops[index].timetable.can_alight)
            .or(first)
    };
    // The calls the passenger could have boarded at: ones the train leaves,
    // with a call at the destination still to come.
    let departure = |index: usize| stops[index].timetable.scheduled_departure();
    let mut boards: Vec<usize> = origins
        .into_iter()
        .filter(|&index| departure(index).is_some() && alight_after(index).is_some())
        .collect();
    if boards.iter().any(|&index| stops[index].timetable.can_board) {
        boards.retain(|&index| stops[index].timetable.can_board);
    }
    let picked = booked_call::exact_calls(stops, &boards, &destinations, hint.booked)
        .or_else(|| {
            picked_before.filter(|(board, _)| board.is_none_or(|board| boards.contains(&board)))
        })
        .or_else(|| booked_call::picked_calls(stops, &boards, &destinations, hint.booked));
    let in_window: Vec<usize> = if hint.has_window() {
        boards
            .iter()
            .copied()
            .filter(|&index| departure(index).is_some_and(|dep| hint.in_window(dep)))
            .collect()
    } else {
        Vec::new()
    };
    // The one of `calls` the pin names (module doc).
    let pinned = |calls: &[usize]| {
        let pin = hint.pin_departure?;
        let gaps: Vec<(Duration, usize)> = calls
            .iter()
            .filter_map(|&index| Some((departure_gap(&stops[index], pin)?, index)))
            .collect();
        let exact = gaps
            .iter()
            .find(|(gap, _)| *gap < Duration::minutes(1))
            .map(|&(_, index)| index);
        exact
            .or_else(|| pin_call.filter(|call| calls.contains(call)))
            .or_else(|| clearly_nearest(gaps))
    };
    let found = picked.is_some();
    let (picked_board, picked_alight) = picked.unwrap_or_default();
    let board = match (picked_board, in_window.as_slice()) {
        (Some(board), _) => board,
        (None, [only]) => *only,
        (None, some) => (!some.is_empty())
            .then(|| pinned(some))
            .flatten()
            .or_else(|| pinned(&boards))
            .or_else(|| some.first().copied())
            .or_else(|| boards.first().copied())?,
    };
    let alight = picked_alight
        .filter(|&alight| alight > board)
        .or_else(|| alight_after(board))?;
    Some((Choice { board, alight }, found))
}

/// The calls a leg boards and ends at, on a train that calls twice at either
/// of its stations: positions in the leg's `trackedTrainState.journeyStops`
/// (from 0) and those calls' timetabled times.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, ts_rs::TS, schemars::JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct LegCalls {
    pub board_stop: u32,
    pub alight_stop: u32,
    pub departure: Option<DateTime<Utc>>,
    pub arrival: Option<DateTime<Utc>>,
}

/// [`LegCalls`] for a leg from `origin` to `destination`; `None` when the
/// train calls once at each (its stations say which calls), or not at both.
pub(crate) fn leg_calls(
    stops: &[JourneyStop],
    origin: &str,
    destination: &str,
    hint: &BoardingHint,
) -> Option<LegCalls> {
    let Choice { board, alight } = choose(stops, origin, destination, hint)?;
    Some(LegCalls {
        board_stop: u32::try_from(board).ok()?,
        alight_stop: u32::try_from(alight).ok()?,
        departure: stops[board].timetable.scheduled_departure(),
        arrival: stops[alight].timetable.scheduled_arrival(),
    })
}

/// What was reported about a leg whose calls were chosen by [`choose`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct LegVisit {
    /// The train's report at the leg's own last call.
    pub evidence: Option<Evidence>,
    /// The delay at that call: measured once it is reported, else forecast.
    pub delay: Option<StopDelay>,
    /// The train has reported at a call after it.
    pub reported_beyond: bool,
    /// The train did not make that call: a TRUST pass, or Darwin cancelled
    /// it ([`skipped`]) and the train has reported beyond it, with nothing
    /// reported at the call. Recorded for good by `leg_outcomes`, so never
    /// set on a doubt.
    pub missed: bool,
    /// When that call is booked: its arrival, else its departure.
    pub due: Option<DateTime<Utc>>,
    /// Which of the train's calls at the station it is, from 0.
    pub ordinal: i32,
    /// Both calls, for the page's connections.
    pub chosen: Option<ChosenCalls>,
    /// The train's reported departure from the call the leg boards at.
    pub boarding: Option<BoardingDeparture>,
}

/// The stop each event belongs to. At a station the train visits once, that
/// visit; at one it visits several times, the visit booked nearest the
/// event's own planned time, when that is less than half as far away as the
/// next nearest. `None` when it could be either's, has no planned time to
/// tell by, or is at none of these stops.
fn place(stops: &[JourneyStop], events: &[MovementEventRow]) -> Vec<Option<usize>> {
    let gap = |index: usize, planned: DateTime<Utc>| {
        let timetable = &stops[index].timetable;
        [
            timetable.working_minute_arrival,
            timetable.working_minute_departure,
            timetable.working_pass,
        ]
        .into_iter()
        .flatten()
        .map(|time| (planned - time).abs())
        .min()
    };
    events
        .iter()
        .map(|event| {
            let visits: Vec<usize> = (0..stops.len())
                .filter(|&index| at(&stops[index], &event.loc_crs))
                .collect();
            if let [only] = visits.as_slice() {
                return Some(*only);
            }
            let planned = event.planned_timestamp?;
            if visits.is_empty() {
                return None;
            }
            clearly_nearest(
                visits
                    .into_iter()
                    .map(|index| Some((gap(index, planned)?, index)))
                    .collect::<Option<Vec<_>>>()?,
            )
        })
        .collect()
}

/// Whether Darwin says the train skips the call `alight`. The Push Port
/// answers for the call itself. Without its answer there is only
/// `trains.skipped_stations`, which names a station and is never cleared:
/// it is about this call when the train has reported at every other call it
/// makes there (or makes no other), and otherwise says nothing.
fn skipped(
    calls: &TrainCalls,
    destination: &str,
    alight: usize,
    reported_at: impl Fn(usize) -> bool,
) -> bool {
    let stops = &calls.stops;
    crate::data::pushport_platform::call_cancelled(stops, alight, &calls.darwin).unwrap_or_else(
        || {
            calls
                .skipped_stations
                .iter()
                .any(|crs| crs.trim().eq_ignore_ascii_case(destination.trim()))
                && calls_at(stops, destination)
                    .into_iter()
                    .all(|index| index == alight || reported_at(index))
        },
    )
}

fn reported(event: &MovementEventRow) -> Option<Reported> {
    Some(Reported {
        actual: event.actual_timestamp?,
        planned: event.planned_timestamp,
        gbtt: event.gbtt_timestamp,
    })
}

/// The two sides of a call for `common::public_delay`, which only reads the
/// gap between the public and working times.
fn sides(stop: &JourneyStop) -> (ScheduledSide, ScheduledSide) {
    let timetable = &stop.timetable;
    let side = |public: Option<DateTime<Utc>>, working: Option<DateTime<Utc>>| ScheduledSide {
        public: public.map(|time| time.time()),
        working: working.map(|time| time.time()),
    };
    (
        side(
            timetable.public_arrival,
            timetable
                .working_arrival
                .or(timetable.working_minute_arrival),
        ),
        side(
            timetable.public_departure,
            timetable
                .working_departure
                .or(timetable.working_minute_departure),
        ),
    )
}

/// The leg's visit from its train's calls and reports, as of `now`. `None`
/// when [`choose`] has nothing to choose.
fn visit(
    calls: &TrainCalls,
    origin: &str,
    destination: &str,
    hint: &BoardingHint,
    working_delay: Option<i32>,
    now: DateTime<Utc>,
) -> Option<LegVisit> {
    let stops = &calls.stops;
    let hint = hint.pinned_in(&calls.stored, origin, destination);
    let Choice { board, alight } = choose(stops, origin, destination, &hint)?;
    let destinations = calls_at(stops, destination);
    let chosen = Nth::new(&calls_at(stops, origin), board)
        .zip(Nth::new(&destinations, alight))
        .map(|(board, alight)| ChosenCalls { board, alight });
    let placed = place(stops, &calls.events);
    // Oldest received first, as `delay_at_stop` takes them.
    let reports = |wanted: usize| {
        calls
            .events
            .iter()
            .zip(&placed)
            .filter(move |(event, index)| {
                **index == Some(wanted) && event.actual_timestamp.is_some_and(|at| at <= now)
            })
            .map(|(event, _)| event)
    };
    let movements = |wanted: usize| -> Vec<CallMovement> {
        reports(wanted)
            .filter_map(|event| {
                Some(CallMovement {
                    kind: MovementKind::from_event_type(event.event_type.as_deref()),
                    reported: reported(event)?,
                })
            })
            .collect()
    };
    let latest = |movements: &[CallMovement], kind: MovementKind| {
        movements.iter().rev().find(|m| m.kind == kind).copied()
    };

    let there = movements(alight);
    let evidence = latest(&there, MovementKind::Arrival)
        .map(|movement| Evidence::Arrival(movement.reported.actual))
        .or_else(|| latest(&there, MovementKind::Departure).map(|_| Evidence::Departure));
    let (arrival, departure) = sides(&stops[alight]);
    let passed = evidence.is_none()
        && reports(alight).any(|event| event.event_type.as_deref() == Some("PASS"));
    let reported_beyond = calls.events.iter().zip(&placed).any(|(event, index)| {
        index.is_some_and(|index| index > alight)
            && event.actual_timestamp.is_some_and(|at| at <= now)
            && matches!(event.event_type.as_deref(), Some("ARRIVAL" | "DEPARTURE"))
    });
    // A report there that could be either call's: it may be this one's.
    let unsure = calls.events.iter().zip(&placed).any(|(event, index)| {
        index.is_none()
            && event
                .loc_crs
                .trim()
                .eq_ignore_ascii_case(destination.trim())
    });
    let missed = evidence.is_none()
        && !unsure
        && (passed
            || (reported_beyond
                && skipped(calls, destination, alight, |index| {
                    movements(index).iter().any(|movement| {
                        matches!(
                            movement.kind,
                            MovementKind::Arrival | MovementKind::Departure
                        )
                    })
                })));

    let boarding =
        latest(&movements(board), MovementKind::Departure).map(|movement| BoardingDeparture {
            actual: movement.reported.actual,
            delay: reported_delay(movement.reported, sides(&stops[board]).1),
        });

    Some(LegVisit {
        evidence,
        delay: delay_at_stop(&there, arrival, departure, working_delay),
        reported_beyond,
        missed,
        due: {
            let timetable = &stops[alight].timetable;
            timetable
                .scheduled_arrival()
                .or_else(|| timetable.scheduled_departure())
        },
        ordinal: i32::try_from(destinations.iter().filter(|&&index| index < alight).count())
            .unwrap_or_default(),
        chosen,
        boarding,
    })
}

#[derive(sqlx::FromRow)]
struct WindowRow {
    id: i64,
    service_date: NaiveDate,
    depart_after: Option<NaiveTime>,
    depart_before: Option<NaiveTime>,
    booked_departure: Option<DateTime<Utc>>,
    booked_arrival: Option<DateTime<Utc>>,
}

/// Each query's [`LegVisit`], in order; `None` where the rule in
/// `leg_arrival` stands. `targets` are the same legs' delay targets. Only a
/// train with two calls at one of its legs' stations has its calls, reports
/// and windows read.
pub(crate) async fn read(
    pool: &PgPool,
    queries: &[EvidenceQuery],
    targets: &[StopDelayTarget],
) -> anyhow::Result<Vec<Option<LegVisit>>> {
    let mut out = vec![None; queries.len()];
    let ends: Vec<(i64, String)> = queries
        .iter()
        .filter_map(|query| {
            Some((
                query.trains_id,
                query.origin.as_deref()?,
                &query.destination,
            ))
        })
        .flat_map(|(id, origin, destination)| {
            [origin, destination.as_str()].map(|crs| (id, crs.trim().to_uppercase()))
        })
        .collect();
    let ids = journey::trains_calling_twice(pool, &ends).await?;
    let trains = journey::calls_for_trains(pool, &ids, |trains_id, stops| {
        queries.iter().any(|query| {
            query.trains_id == trains_id
                && query.origin.as_deref().is_some_and(|origin| {
                    choose(stops, origin, &query.destination, &BoardingHint::default()).is_some()
                })
        })
    })
    .await?;
    if trains.is_empty() {
        return Ok(out);
    }
    let leg_ids: Vec<i64> = queries
        .iter()
        .filter(|query| trains.contains_key(&query.trains_id))
        .filter_map(|query| query.leg_id)
        .collect();
    let windows: HashMap<i64, WindowRow> = sqlx::query_as::<_, WindowRow>(
        "SELECT id, service_date, depart_after, depart_before, booked_departure, booked_arrival \
         FROM journey_legs WHERE id = ANY($1)",
    )
    .bind(&leg_ids)
    .fetch_all(pool)
    .await?
    .into_iter()
    .map(|row| (row.id, row))
    .collect();
    let now = Utc::now();
    for ((query, target), slot) in queries.iter().zip(targets).zip(&mut out) {
        let (Some(calls), Some(origin)) = (trains.get(&query.trains_id), query.origin.as_deref())
        else {
            continue;
        };
        let window = query.leg_id.and_then(|id| windows.get(&id));
        let hint = BoardingHint {
            service_date: window.map(|row| row.service_date),
            depart_after: window.and_then(|row| row.depart_after),
            depart_before: window.and_then(|row| row.depart_before),
            pin_departure: query.planned_departure,
            pin_call: None,
            picked: None,
            chosen: None,
            booked: window.map_or_else(BookedCall::default, |row| BookedCall {
                departure: row.booked_departure,
                arrival: row.booked_arrival,
            }),
        };
        *slot = visit(
            calls,
            origin,
            &query.destination,
            &hint,
            target.working_delay_minutes,
            now,
        );
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use chrono::Duration;
    use common::public_delay::DelayBasis;
    use schedule_query::CallingPointKind;

    use super::*;

    const DATE: &str = "2026-12-01";

    /// `minute` minutes after midnight on [`DATE`] (London, UTC in December).
    fn t(minute: i64) -> DateTime<Utc> {
        "2026-12-01T00:00:00Z".parse::<DateTime<Utc>>().unwrap() + Duration::minutes(minute)
    }

    /// A call at `crs`: public and working times the same.
    fn call(crs: &str, arrival: Option<i64>, departure: Option<i64>) -> JourneyStop {
        let mut stop = journey::test_support::stop(
            crs,
            &format!("{crs}TPL"),
            CallingPointKind::Intermediate,
            None,
        );
        let timetable = &mut stop.timetable;
        timetable.public_arrival = arrival.map(t);
        timetable.working_arrival = arrival.map(t);
        timetable.working_minute_arrival = arrival.map(t);
        timetable.public_departure = departure.map(t);
        timetable.working_departure = departure.map(t);
        timetable.working_minute_departure = departure.map(t);
        timetable.can_board = departure.is_some();
        timetable.can_alight = arrival.is_some();
        stop
    }

    /// EUS 10:00, MKC 10:30, NMP 10:50, MKC 11:10, STA 11:40.
    fn twice() -> Vec<JourneyStop> {
        vec![
            call("EUS", None, Some(600)),
            call("MKC", Some(630), Some(631)),
            call("NMP", Some(650), Some(651)),
            call("MKC", Some(670), Some(671)),
            call("STA", Some(700), None),
        ]
    }

    /// A report booked at `booked`, `late` minutes after it, with TRUST's
    /// own public time.
    fn report(crs: &str, kind: &str, booked: i64, late: i64) -> MovementEventRow {
        MovementEventRow {
            loc_crs: crs.to_string(),
            event_type: Some(kind.to_string()),
            planned_timestamp: Some(t(booked)),
            actual_timestamp: Some(t(booked + late)),
            variation_status: None,
            gbtt_timestamp: Some(t(booked)),
            platform: None,
        }
    }

    fn train(stops: Vec<JourneyStop>, events: Vec<MovementEventRow>) -> TrainCalls {
        TrainCalls {
            stops,
            events,
            ..TrainCalls::default()
        }
    }

    fn window(after: Option<&str>, before: Option<&str>) -> BoardingHint {
        BoardingHint {
            service_date: Some(DATE.parse().unwrap()),
            depart_after: after.map(|time| time.parse().unwrap()),
            depart_before: before.map(|time| time.parse().unwrap()),
            ..NO_HINT
        }
    }

    fn read_leg(calls: &TrainCalls, from: &str, to: &str, hint: &BoardingHint) -> LegVisit {
        visit(calls, from, to, hint, Some(4), t(2000)).expect("a leg with a choice of calls")
    }

    fn minutes(delay: Option<StopDelay>) -> Option<(i32, bool)> {
        delay.map(|delay| (delay.minutes, delay.provisional))
    }

    const NO_HINT: BoardingHint = BoardingHint {
        service_date: None,
        depart_after: None,
        depart_before: None,
        pin_departure: None,
        pin_call: None,
        picked: None,
        chosen: None,
        booked: BookedCall {
            departure: None,
            arrival: None,
        },
    };

    #[test]
    fn a_leg_ends_at_the_first_call_after_boarding_whatever_the_train_reports_later() {
        let first = vec![
            report("EUS", "DEPARTURE", 600, 0),
            report("MKC", "ARRIVAL", 630, 2),
        ];
        let mut both = first.clone();
        both.extend([
            report("MKC", "DEPARTURE", 631, 2),
            report("NMP", "ARRIVAL", 650, 5),
            report("MKC", "ARRIVAL", 670, 25),
        ]);
        for events in [first, both] {
            let got = read_leg(&train(twice(), events), "EUS", "MKC", &NO_HINT);
            assert_eq!(got.evidence, Some(Evidence::Arrival(t(632))));
            assert_eq!(minutes(got.delay), Some((2, false)));
            assert_eq!((got.ordinal, got.due), (0, Some(t(630))));
            assert!(!got.missed);
        }
    }

    #[test]
    fn the_boarding_call_comes_from_the_window_then_the_pin_then_the_first() {
        let choice = |hint: &BoardingHint| choose(&twice(), "MKC", "STA", hint).map(|c| c.board);
        assert_eq!(choice(&NO_HINT), Some(1));
        assert_eq!(choice(&window(Some("10:45"), None)), Some(3));
        assert_eq!(choice(&window(None, Some("10:45"))), Some(1));
        // Both calls, or neither, in the window: it says nothing.
        assert_eq!(choice(&window(Some("10:00"), Some("12:00"))), Some(1));
        assert_eq!(choice(&window(Some("12:00"), None)), Some(1));
        let pinned = BoardingHint {
            pin_departure: Some(t(671)),
            ..window(Some("10:00"), Some("12:00"))
        };
        assert_eq!(choice(&pinned), Some(3));
        // A window that names one call beats a scheduled departure, which a
        // picked train only takes from its own start.
        let windowed = BoardingHint {
            pin_departure: Some(t(631)),
            ..window(Some("10:45"), None)
        };
        assert_eq!(choice(&windowed), Some(3));
        // Only a call with the destination still to come can be boarded at.
        assert_eq!(
            choose(&twice(), "MKC", "NMP", &window(Some("10:45"), None)),
            Some(Choice {
                board: 1,
                alight: 2
            })
        );
    }

    /// [`twice`], every call this many minutes later.
    fn retimed(later: i64) -> Vec<JourneyStop> {
        let mut stops = twice();
        for stop in &mut stops {
            let timetable = &mut stop.timetable;
            for time in [
                &mut timetable.public_arrival,
                &mut timetable.working_arrival,
                &mut timetable.working_minute_arrival,
                &mut timetable.public_departure,
                &mut timetable.working_departure,
                &mut timetable.working_minute_departure,
            ] {
                *time = time.map(|time| time + Duration::minutes(later));
            }
        }
        stops
    }

    #[test]
    fn a_pin_means_the_call_it_was_picked_at_after_a_retiming() {
        let pin = |minute| BoardingHint {
            pin_departure: Some(t(minute)),
            ..NO_HINT
        };
        let board = |stops: &[JourneyStop], hint: &BoardingHint| {
            choose(stops, "MKC", "STA", hint).map(|choice| choice.board)
        };
        // Booked 10:31 and 11:11. A minute's retiming keeps the second call,
        // with or without the stored calls.
        assert_eq!(board(&retimed(1), &pin(671)), Some(3));
        let found = pin(671).pinned_in(&twice(), "MKC", "STA");
        assert_eq!(board(&retimed(1), &found), Some(3));
        // 20 minutes later the pin is as near to one call as to the other:
        // only the stored calls say which was meant.
        assert_eq!(board(&retimed(20), &pin(671)), Some(1));
        assert_eq!(board(&retimed(20), &found), Some(3));
        // 40 minutes later the first call leaves when the second did. That is
        // read as the call at the pin's own minute (the accepted limit) ...
        assert_eq!(board(&retimed(40), &found), Some(1));
        // ... because as many calls need not be the same ones: the 10:31 is
        // dropped and an 11:51 added, and 11:11 is now the first.
        let mut others = twice();
        others.remove(1);
        others.insert(3, call("MKC", Some(710), Some(711)));
        others[4] = call("STA", Some(740), None);
        assert_eq!(board(&others, &found), Some(2));
        // Not a stored time (picked since the retiming): the nearest.
        let since = pin(672).pinned_in(&twice(), "MKC", "STA");
        assert_eq!(since.pin_call, None);
        assert_eq!(board(&retimed(1), &since), Some(3));
        // Not clearly nearer one of them: it says nothing.
        assert_eq!(board(&twice(), &pin(652)), Some(1));
        // The train now calls once more there: no telling which is which, so
        // the nearest.
        let mut more = twice();
        more.insert(1, call("MKC", Some(610), Some(611)));
        assert_eq!(board(&more, &found), Some(4));

        let calls = TrainCalls {
            stored: twice(),
            ..train(
                retimed(20),
                vec![
                    report("MKC", "DEPARTURE", 651, 1),
                    report("MKC", "DEPARTURE", 691, 2),
                ],
            )
        };
        let got = read_leg(&calls, "MKC", "STA", &pin(671));
        assert_eq!(got.boarding.map(|boarding| boarding.actual), Some(t(693)));
    }

    #[test]
    fn a_pin_is_looked_for_inside_the_window_first() {
        // MKC 10:11, 10:31 and 11:11, and a pin at 10:50: between the last
        // two, so of all three calls it names none. The window holds the first
        // two, and it is clearly nearer the second of those.
        let mut stops = twice();
        stops.insert(1, call("MKC", Some(610), Some(611)));
        let choice = |pin: i64, hint: BoardingHint| {
            let hint = BoardingHint {
                pin_departure: Some(t(pin)),
                ..hint
            };
            choose(&stops, "MKC", "STA", &hint).map(|choice| choice.board)
        };
        assert_eq!(choice(650, NO_HINT), Some(1));
        assert_eq!(choice(650, window(None, Some("10:45"))), Some(2));
    }

    #[test]
    fn calls_already_chosen_are_found_in_another_copy_of_the_timetable() {
        // The window holds the second call only once the train is retimed.
        let hint = window(Some("11:20"), None);
        let first = Choice {
            board: 1,
            alight: 4,
        };
        let second = Choice { board: 3, ..first };
        assert_eq!(choose(&twice(), "MKC", "STA", &hint), Some(first));
        let got = read_leg(&train(retimed(10), Vec::new()), "MKC", "STA", &hint);
        let hint = BoardingHint {
            chosen: got.chosen,
            ..hint
        };
        assert_eq!(choose(&twice(), "MKC", "STA", &hint), Some(second));
        // Not on stops with another number of calls there.
        let mut more = twice();
        more.insert(1, call("MKC", Some(610), Some(611)));
        assert_eq!(
            choose(&more, "MKC", "STA", &hint).map(|choice| choice.board),
            Some(1)
        );
    }

    #[test]
    fn the_calls_picked_beat_the_window_the_pin_and_the_first_call() {
        // Everything else says the first call.
        let hint = |departure: Option<i64>, arrival: Option<i64>| BoardingHint {
            pin_departure: Some(t(631)),
            booked: BookedCall {
                departure: departure.map(t),
                arrival: arrival.map(t),
            },
            ..window(None, Some("10:45"))
        };
        let board = |hint: &BoardingHint| choose(&twice(), "MKC", "STA", hint).map(|c| c.board);
        assert_eq!(board(&hint(Some(671), Some(700))), Some(3));
        assert_eq!(board(&hint(Some(671), None)), Some(3));
        // Nothing stored, or another train's times: the rule.
        assert_eq!(board(&hint(None, None)), Some(1));
        assert_eq!(board(&hint(Some(1100), Some(1130))), Some(1));

        // Getting off at the second call.
        let alight = |hint: &BoardingHint| choose(&twice(), "EUS", "MKC", hint).map(|c| c.alight);
        assert_eq!(alight(&hint(Some(600), Some(670))), Some(3));
        assert_eq!(alight(&hint(None, Some(670))), Some(3));
        assert_eq!(alight(&hint(Some(600), None)), Some(1));

        let calls = leg_calls(&twice(), "EUS", "MKC", &hint(Some(600), Some(670))).unwrap();
        assert_eq!((calls.board_stop, calls.alight_stop), (0, 3));
        assert_eq!(
            (calls.departure, calls.arrival),
            (Some(t(600)), Some(t(670)))
        );
        // The train is retimed by 20 minutes, so the time picked is as near to
        // one call as to the other: the stored calls say it was the second.
        let picked = BoardingHint {
            booked: hint(Some(671), Some(700)).booked,
            ..NO_HINT
        };
        let calls = TrainCalls {
            stored: twice(),
            ..train(
                retimed(20),
                vec![
                    report("MKC", "DEPARTURE", 651, 1),
                    report("MKC", "DEPARTURE", 691, 2),
                ],
            )
        };
        let got = read_leg(&calls, "MKC", "STA", &picked);
        assert_eq!(got.boarding.map(|boarding| boarding.actual), Some(t(693)));
        // By 40 minutes the first call leaves at the minute picked, but it does
        // not arrive at the one picked, so it is not taken for that call.
        let found = picked.pinned_in(&twice(), "MKC", "STA");
        let retimed = |hint: &BoardingHint| {
            choose(&retimed(40), "MKC", "STA", hint).map(|choice| choice.board)
        };
        assert_eq!(retimed(&found), Some(3));
        // With no arrival stored it is: the accepted limit.
        let found = BoardingHint {
            booked: hint(Some(671), None).booked,
            ..NO_HINT
        }
        .pinned_in(&twice(), "MKC", "STA");
        assert_eq!(retimed(&found), Some(1));
        // Nothing to choose, nothing said.
        assert_eq!(leg_calls(&twice(), "EUS", "STA", &NO_HINT), None);
    }

    #[test]
    fn a_leg_boarding_at_the_second_call_reads_its_departure_there() {
        let events = vec![
            report("MKC", "DEPARTURE", 631, 1),
            report("MKC", "DEPARTURE", 671, 9),
            report("STA", "ARRIVAL", 700, 8),
        ];
        let calls = train(twice(), events);
        let second = read_leg(&calls, "MKC", "STA", &window(Some("11:00"), None));
        assert_eq!(second.boarding.map(|b| b.actual), Some(t(680)));
        assert_eq!(
            second.boarding.and_then(|b| b.delay).map(|d| d.minutes),
            Some(9)
        );
        assert_eq!(second.evidence, Some(Evidence::Arrival(t(708))));
        let first = read_leg(&calls, "MKC", "STA", &NO_HINT);
        assert_eq!(first.boarding.map(|b| b.actual), Some(t(632)));
    }

    #[test]
    fn a_whole_loop_ends_at_the_return_not_the_departure() {
        let stops = vec![
            call("ZLA", None, Some(540)),
            call("ZLB", Some(570), Some(571)),
            call("ZLA", Some(600), None),
        ];
        let mut events = vec![report("ZLA", "DEPARTURE", 540, 7)];
        let before = read_leg(
            &train(stops.clone(), events.clone()),
            "ZLA",
            "ZLA",
            &NO_HINT,
        );
        assert_eq!((before.evidence, before.ordinal), (None, 1));
        assert_eq!(minutes(before.delay), Some((4, true)));
        events.push(report("ZLA", "ARRIVAL", 600, 3));
        let after = read_leg(&train(stops, events), "ZLA", "ZLA", &NO_HINT);
        assert_eq!(after.evidence, Some(Evidence::Arrival(t(603))));
        assert_eq!(minutes(after.delay), Some((3, false)));
    }

    #[test]
    fn calls_either_side_of_midnight_are_told_apart() {
        // MRF 23:50, then 00:25 the next day.
        let stops = vec![
            call("LIV", None, Some(1410)),
            call("MRF", Some(1430), Some(1431)),
            call("LEA", Some(1450), Some(1451)),
            call("MRF", Some(1465), Some(1466)),
            call("LIV", Some(1490), None),
        ];
        let events = vec![
            report("MRF", "ARRIVAL", 1430, 15),
            report("MRF", "ARRIVAL", 1465, 1),
        ];
        let calls = train(stops.clone(), events);
        let first = read_leg(&calls, "LIV", "MRF", &NO_HINT);
        assert_eq!(first.evidence, Some(Evidence::Arrival(t(1445))));
        assert_eq!(minutes(first.delay), Some((15, false)));
        // A bound is on the service date itself, as in the picker: 00:26 is
        // after any `departAfter` and past any `departBefore`.
        let choice = |hint| choose(&stops, "MRF", "LIV", &hint).map(|c| c.board);
        assert_eq!(choice(window(Some("23:55"), None)), Some(3));
        assert_eq!(choice(window(None, Some("23:55"))), Some(1));
    }

    #[test]
    fn a_later_call_does_not_stand_in_for_one_the_train_did_not_make() {
        let later = report("MKC", "ARRIVAL", 670, 0);
        // TRUST saw it run through the first call.
        let passed = train(twice(), vec![report("MKC", "PASS", 630, 1), later.clone()]);
        let mut skipped = train(twice(), vec![later.clone()]);
        skipped.skipped_stations = vec!["mkc".to_string()];
        for calls in [passed, skipped.clone()] {
            let got = read_leg(&calls, "EUS", "MKC", &NO_HINT);
            assert_eq!(got.evidence, None);
            assert!(got.missed && got.reported_beyond);
            assert_eq!(minutes(got.delay), Some((4, true)));
        }
        // Darwin's list alone is not enough before the train is beyond it.
        skipped.events = vec![report("EUS", "DEPARTURE", 600, 0)];
        assert!(!read_leg(&skipped, "EUS", "MKC", &NO_HINT).missed);
        // Nor does it matter once the call is reported.
        skipped.events = vec![report("MKC", "ARRIVAL", 630, 0), later];
        assert!(!read_leg(&skipped, "EUS", "MKC", &NO_HINT).missed);
    }

    /// `trains.skipped_stations` names the station: it may be the second
    /// call that is skipped, and the leg's own simply not reported.
    #[test]
    fn a_skipped_station_is_the_legs_call_only_when_every_other_call_was_reported() {
        let mut calls = train(
            twice(),
            vec![
                report("NMP", "DEPARTURE", 651, 0),
                report("STA", "ARRIVAL", 700, 0),
            ],
        );
        calls.skipped_stations = vec!["MKC".to_string()];
        let got = read_leg(&calls, "EUS", "MKC", &NO_HINT);
        assert_eq!((got.evidence, got.missed), (None, false));
        assert!(got.reported_beyond);
        // The train called there the second time: the list means the first.
        calls.events.push(report("MKC", "DEPARTURE", 671, 0));
        assert!(read_leg(&calls, "EUS", "MKC", &NO_HINT).missed);
        // One call at the destination, two at the origin: no doubt.
        let mut once = train(twice(), vec![report("STA", "ARRIVAL", 700, 0)]);
        once.skipped_stations = vec!["NMP".to_string()];
        assert!(read_leg(&once, "MKC", "NMP", &NO_HINT).missed);
    }

    #[test]
    fn the_push_ports_word_on_the_call_beats_the_skipped_stations() {
        let push_port = |minute: &str, cancelled: bool| ds_store::darwin::DarwinCall {
            tiploc: "MKCTPL".to_string(),
            wta: minute.to_string(),
            wtd: String::new(),
            wtp: String::new(),
            planned_platform: None,
            is_cancelled: cancelled,
            platform: None,
            platform_confirmed: false,
            platform_suppressed: false,
            platform_cis_suppressed: false,
            platform_basis: None,
            arrival_et: None,
            departure_et: None,
            updated_at: t(0),
        };
        let mut calls = train(twice(), vec![report("MKC", "ARRIVAL", 670, 0)]);
        calls.skipped_stations = vec!["MKC".to_string()];
        calls.darwin = vec![push_port("10:30", false), push_port("11:10", true)];
        assert!(!read_leg(&calls, "EUS", "MKC", &NO_HINT).missed);
        calls.skipped_stations.clear();
        calls.darwin = vec![push_port("10:30", true), push_port("11:10", false)];
        assert!(read_leg(&calls, "EUS", "MKC", &NO_HINT).missed);
    }

    #[test]
    fn a_report_that_could_be_either_calls_is_neithers() {
        // Booked 10:30 and 11:10. 10:38 is still the first's; 10:48 is 17
        // minutes from one and 22 from the other.
        let at = |booked| {
            let mut calls = train(
                twice(),
                vec![
                    report("MKC", "ARRIVAL", booked, 0),
                    report("STA", "ARRIVAL", 700, 0),
                ],
            );
            calls.skipped_stations = vec!["MKC".to_string()];
            read_leg(&calls, "EUS", "MKC", &NO_HINT)
        };
        assert_eq!(at(638).evidence, Some(Evidence::Arrival(t(638))));
        let unsure = at(648);
        assert_eq!((unsure.evidence, unsure.missed), (None, false));
        // Nor is one with no planned time.
        let mut unplanned = report("MKC", "ARRIVAL", 630, 0);
        unplanned.planned_timestamp = None;
        let got = read_leg(&train(twice(), vec![unplanned]), "EUS", "MKC", &NO_HINT);
        assert_eq!((got.evidence, got.missed), (None, false));
    }

    #[test]
    fn a_call_with_no_report_claims_no_arrival_from_another() {
        // Nothing reported before the second call, so only its booked time
        // says which one it is.
        let got = read_leg(
            &train(twice(), vec![report("MKC", "ARRIVAL", 670, 3)]),
            "EUS",
            "MKC",
            &NO_HINT,
        );
        assert_eq!((got.evidence, got.missed), (None, false));
        assert!(got.reported_beyond);
        assert_eq!(minutes(got.delay), Some((4, true)));
        // A departure alone is the evidence, with no arrival time.
        let left = read_leg(
            &train(twice(), vec![report("MKC", "DEPARTURE", 631, 2)]),
            "EUS",
            "MKC",
            &NO_HINT,
        );
        assert_eq!(left.evidence, Some(Evidence::Departure));
    }

    #[test]
    fn a_report_still_to_come_is_not_evidence() {
        let calls = train(twice(), vec![report("MKC", "ARRIVAL", 630, 0)]);
        let got = visit(&calls, "EUS", "MKC", &NO_HINT, Some(4), t(620)).unwrap();
        assert_eq!(got.evidence, None);
    }

    #[test]
    fn the_delay_is_against_the_chosen_calls_own_public_time() {
        // Public two minutes after working at the first call, the same at
        // the second.
        let mut stops = twice();
        stops[1].timetable.public_arrival = Some(t(632));
        let mut arrival = report("MKC", "ARRIVAL", 630, 5);
        arrival.gbtt_timestamp = None;
        let got = read_leg(&train(stops, vec![arrival]), "EUS", "MKC", &NO_HINT);
        let delay = got.delay.unwrap();
        assert_eq!(delay.minutes, 3);
        assert_eq!(delay.basis, DelayBasis::PublicSchedule);
    }

    #[test]
    fn there_is_nothing_to_choose_without_a_second_call_or_a_timetable() {
        assert_eq!(choose(&twice(), "EUS", "STA", &NO_HINT), None);
        assert_eq!(choose(&twice(), "EUS", "NMP", &NO_HINT), None);
        assert_eq!(choose(&[], "EUS", "MKC", &NO_HINT), None);
        // Not called at, or only before the origin.
        assert_eq!(choose(&twice(), "YRK", "MKC", &NO_HINT), None);
        assert_eq!(choose(&twice(), "STA", "MKC", &NO_HINT), None);
        // Running through a station is not calling there.
        let mut through = twice();
        through[1].timetable.passing_point = true;
        assert_eq!(choose(&through, "EUS", "MKC", &NO_HINT), None);
        // A pick-up-only call is not one to get off at.
        let mut pick_up = twice();
        pick_up[1].timetable.can_alight = false;
        assert_eq!(
            choose(&pick_up, "EUS", "MKC", &NO_HINT),
            Some(Choice {
                board: 0,
                alight: 3
            })
        );
    }
}
