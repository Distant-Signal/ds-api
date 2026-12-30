//! `/Trips/plan?acrossMidnight=true` (2026-10-20): merging two service
//! dates' plans into one.
//!
//! Between midnight and the early morning, trains of two service dates run
//! at once: date D's late trains (their calls stored past 1440) and date
//! D+1's first ones. A request for "the morning after D" (`dayOffset=1`)
//! searches only D's trains; with `acrossMidnight` the route also plans
//! D+1 from the same clock time and this module merges the two.
//!
//! It works on finished [`SegmentResult`]s (searched, live-checked and with
//! leg details attached, per date), so the searches themselves are
//! untouched. Spec:
//! docs/superpowers/specs/2026-10-19-trips-plan-arrive-by-design.md §3.3.

use std::collections::{HashSet, VecDeque};

use schedule_query::InterchangeData;
use trip_planner::AlternativeKind;
use trip_planner::options::rides::{Ride, Step, Times, has_tight_change, main_ride, rides};
use trip_planner::options::{self, Direction, MAX_ALTERNATIVES, within_bound};

use super::trip_plan_departures::{self, Journey, journeys};
use super::trip_planning_itinerary::{AlternativeRoute, PlannedLeg, SegmentResult, TimeBound};

const DAY_MIN: u32 = 1440;

/// `later`'s times moved onto `earlier`'s clock: a day on. Its legs keep
/// their own `serviceDate` and day offsets, which already describe them.
fn shift_a_day(mut segments: Vec<SegmentResult>) -> Vec<SegmentResult> {
    for segment in &mut segments {
        segment.depart_after_min = segment.depart_after_min.map(|m| m + DAY_MIN);
        segment.arrive_by_min = segment.arrive_by_min.map(|m| m + DAY_MIN);
        if let Some(reached) = &mut segment.reached {
            reached.next = reached.next.map(|m| m + DAY_MIN);
        }
        for itinerary in &mut segment.itineraries {
            itinerary.departure_min += DAY_MIN;
            itinerary.arrival_min += DAY_MIN;
            for leg in &mut itinerary.legs {
                if let PlannedLeg::Train {
                    departure_min,
                    arrival_min,
                    ..
                } = leg
                {
                    *departure_min += DAY_MIN;
                    *arrival_min += DAY_MIN;
                }
            }
        }
    }
    segments
}

/// Trains ridden end to end, less one; a ride continuing through a
/// waypoint counts once (as `journey_summaries` counts).
fn changes(journey: &Journey) -> u32 {
    let rides: usize = journey
        .iter()
        .map(|part| {
            part.legs
                .iter()
                .filter(|leg| matches!(leg, PlannedLeg::Train { .. }))
                .count()
                - usize::from(part.continues_previous_train)
        })
        .sum();
    u32::try_from(rides.saturating_sub(1)).unwrap_or(u32::MAX)
}

fn departure(journey: &Journey) -> u32 {
    journey.first().map_or(0, |part| part.departure_min)
}

fn arrival(journey: &Journey) -> u32 {
    journey.last().map_or(0, |part| part.arrival_min)
}

/// What makes two journeys the same: every leg as served, at the same times.
fn identity(journey: &Journey) -> String {
    let parts: Vec<(String, u32, u32)> = journey
        .iter()
        .map(|part| {
            (
                serde_json::to_string(&part.legs).unwrap_or_default(),
                part.departure_min,
                part.arrival_min,
            )
        })
        .collect();
    serde_json::to_string(&parts).unwrap_or_default()
}

/// The ordering rule each search mode already uses, as a sort key (smaller
/// is better). Arrive-by: the latest departure, then the earliest arrival.
/// Depart-after: the earliest arrival, then the latest departure.
fn rank(journey: &Journey, arrive_by: bool) -> (u32, u32) {
    if arrive_by {
        (u32::MAX - departure(journey), arrival(journey))
    } else {
        (arrival(journey), u32::MAX - departure(journey))
    }
}

fn legs(journey: &Journey) -> impl Iterator<Item = &PlannedLeg> {
    journey.iter().flat_map(|part| &part.legs)
}

fn rides_of(journey: &Journey) -> Vec<Ride<'_>> {
    rides(legs(journey).map(|leg| match leg {
        PlannedLeg::Transfer { minutes, .. } => Step::Walk(minutes.unsigned_abs()),
        PlannedLeg::Train {
            train_uid,
            from_tiploc,
            departure_min,
            arrival_min,
            ..
        } => Step::Ride(Ride {
            uid: train_uid,
            from_tiploc,
            departure_min: *departure_min,
            arrival_min: *arrival_min,
            walked: 0,
        }),
    }))
}

/// The train of the longest ride.
fn main_train(journey: &Journey) -> Option<String> {
    main_ride(&rides_of(journey)).map(|ride| ride.uid.to_string())
}

/// Who runs the longest ride.
fn main_operator(journey: &Journey) -> Option<String> {
    let main = main_train(journey)?;
    legs(journey).find_map(|leg| match leg {
        PlannedLeg::Train {
            train_uid,
            operator,
            ..
        } if *train_uid == main => operator.clone(),
        _ => None,
    })
}

fn times(journey: &Journey) -> Option<Times> {
    Times::new(&rides_of(journey), (departure(journey), arrival(journey)))
}

/// What [`merge_across_midnight`] fills `results=options` with, when it has a
/// `count`.
#[derive(Clone, Copy)]
pub struct Fill<'a> {
    pub count: usize,
    pub interchange: &'a InterchangeData,
    pub change_extra_minutes: u32,
}

/// Fills `kept`, the merged Pareto set, up to the count as
/// `trip_planner::compare` does: other routes, other operators, more time for
/// a tight change, then the next departures. `rest` is all the two dates found
/// beside it, each marked for its own date's best, so what is no option beside
/// this one can still be a next departure.
fn fill(kept: &mut Vec<Journey>, mut rest: Vec<Journey>, direction: Direction, asked: Fill<'_>) {
    let arrive_by = direction == Direction::ArriveBy;
    let top = |kept: &[Journey]| {
        kept.iter()
            .min_by_key(|journey| {
                options::rank(
                    direction,
                    departure(journey),
                    arrival(journey),
                    changes(journey),
                )
            })
            .cloned()
    };
    let Some(best) = top(kept) else {
        return;
    };
    let near = |journey: &Journey| {
        within_bound(
            direction,
            (departure(&best), arrival(&best)),
            (departure(journey), arrival(journey)),
        )
    };
    let tight = |journey: &Journey| {
        has_tight_change(
            &rides_of(journey),
            asked.interchange,
            asked.change_extra_minutes,
        )
    };
    let kind = |journey: &Journey| Some(journey.first()?.alternative.as_ref()?.kind);
    rest.sort_by_key(|journey| rank(journey, arrive_by));
    let mut operators = vec![main_operator(&best)];
    let (mut others, mut routes, mut roomy) = (Vec::new(), Vec::new(), Vec::new());
    let mut left = Vec::new();
    for journey in rest {
        let by = main_operator(&journey);
        match kind(&journey).filter(|_| near(&journey)) {
            Some(AlternativeKind::OtherOperator(_)) if !operators.contains(&by) => {
                operators.push(by);
                others.push(journey);
            }
            Some(AlternativeKind::Route) if routes.len() < MAX_ALTERNATIVES => routes.push(journey),
            Some(AlternativeKind::MoreTimeToChange) => roomy.push(journey),
            _ => left.push(journey),
        }
    }
    let room = asked.count.saturating_sub(kept.len());
    kept.extend(routes.into_iter().take(room));
    // A route that ties with the best can rank above it.
    let by = top(kept).as_ref().and_then(main_operator);
    left.extend(others.extract_if(.., |other| main_operator(other) == by));
    let room = asked.count.saturating_sub(kept.len());
    kept.extend(others.into_iter().take(room));
    let mut roomy = roomy.into_iter();
    if kept.len() < asked.count && !kept.iter().any(|journey| near(journey) && !tight(journey)) {
        kept.extend(roomy.next());
    }
    left.extend(roomy);
    left.sort_by_key(|journey| rank(journey, arrive_by));
    // Another operator's may beat it.
    let Some(mut best) = top(kept).as_ref().and_then(times) else {
        return;
    };
    let mut left = VecDeque::from(left);
    while let Some(mut journey) = left.pop_front() {
        if kept.len() >= asked.count {
            return;
        }
        let main = main_train(&journey);
        let Some(found) = times(&journey).filter(|times| times.fills(&best, direction)) else {
            continue;
        };
        if kept.iter().any(|other| main_train(other) == main) {
            continue;
        }
        // `left` has its best first, so at most one beats it.
        if found.beats(&best, direction) {
            best = found;
            // Its own operator is no other one now, and with time to change no
            // option has more. Those can still be later trains.
            let (by, tight) = (main_operator(&journey), tight(&journey));
            left.extend(kept.extract_if(.., |other| match kind(other) {
                Some(AlternativeKind::OtherOperator(_)) => main_operator(other) == by,
                Some(AlternativeKind::MoreTimeToChange) => !tight,
                _ => false,
            }));
            left.make_contiguous()
                .sort_by_key(|journey| rank(journey, arrive_by));
        }
        for part in &mut journey {
            part.alternative = Some(AlternativeRoute {
                via_crs: None,
                kind: AlternativeKind::NextDeparture,
            });
        }
        kept.push(journey);
    }
}

/// Merges `earlier`'s plan (service date D) with `later`'s (D+1, searched
/// from the same clock time a day on). Identical journeys are kept once,
/// and the result follows the ordering rules a single date's plan does:
///
/// - `fastest`: the one best journey;
/// - `options`: per number of changes, fewest first, the best journey,
///   kept only when it beats every one with fewer changes; then the
///   alternative routes (DS-196) of either date still within the detour
///   bound of the merged best journey, best first, at most
///   `trip_planner::options::MAX_ALTERNATIVES`. With a `count`,
///   [`Fill`] adds the rest instead.
///
/// Segment metadata comes from `earlier` (the request's own date), except
/// `cappedByMaxChanges` (either), the waypoint deadlines (the widest of
/// the two) and `noResultReason` (cleared when the merge has a journey).
pub fn merge_across_midnight(
    earlier: Vec<SegmentResult>,
    later: Vec<SegmentResult>,
    time: TimeBound,
    results: &str,
    filled: Option<Fill<'_>>,
) -> Vec<SegmentResult> {
    let later = shift_a_day(later);
    if later.len() != earlier.len() {
        return earlier;
    }
    let arrive_by = matches!(time, TimeBound::ArriveBy(_));

    let mut seen = HashSet::new();
    let (mut alternatives, mut pool): (Vec<Journey>, Vec<Journey>) = journeys(&earlier)
        .into_iter()
        .chain(journeys(&later))
        .filter(|journey| seen.insert(identity(journey)))
        .partition(|journey| {
            journey
                .first()
                .is_some_and(|part| part.alternative.is_some())
        });
    pool.sort_by_key(|journey| (changes(journey), rank(journey, arrive_by)));
    let mut beaten: Vec<Journey> = Vec::new();

    let selected: Vec<Journey> = if results == "fastest" {
        pool.into_iter()
            .min_by_key(|journey| rank(journey, arrive_by))
            .into_iter()
            .collect()
    } else {
        let mut kept: Vec<Journey> = Vec::new();
        for journey in pool {
            let beats_kept = kept
                .iter()
                .all(|best| rank(&journey, arrive_by).0 < rank(best, arrive_by).0);
            // `pool` is sorted by changes then rank, so the first of each
            // change count is its best.
            let new_count = kept
                .last()
                .is_none_or(|last| changes(last) < changes(&journey));
            if beats_kept && new_count {
                kept.push(journey);
            } else {
                beaten.push(journey);
            }
        }
        let direction = if arrive_by {
            Direction::ArriveBy
        } else {
            Direction::DepartAfter
        };
        if let Some(asked) = filled {
            alternatives.extend(beaten);
            fill(&mut kept, alternatives, direction, asked);
        } else if let Some(best) = kept.iter().min_by_key(|journey| rank(journey, arrive_by)) {
            let best = (departure(best), arrival(best));
            alternatives.retain(|journey| {
                within_bound(direction, best, (departure(journey), arrival(journey)))
            });
            alternatives.sort_by_key(|journey| rank(journey, arrive_by));
            alternatives.truncate(MAX_ALTERNATIVES);
            kept.extend(alternatives);
        }
        kept
    };

    earlier
        .into_iter()
        .zip(later)
        .enumerate()
        .map(|(s, (first, second))| SegmentResult {
            itineraries: selected.iter().map(|journey| journey[s].clone()).collect(),
            capped_by_max_changes: first.capped_by_max_changes || second.capped_by_max_changes,
            depart_after_min: min_some(first.depart_after_min, second.depart_after_min),
            arrive_by_min: first.arrive_by_min.max(second.arrive_by_min),
            no_result_reason: if selected.is_empty() {
                first.no_result_reason.or(second.no_result_reason)
            } else {
                None
            },
            reached: None,
            origin_crs: first.origin_crs,
            destination_crs: first.destination_crs,
        })
        .collect()
}

/// [`merge_across_midnight`] for `results=departures`: the next `count` of
/// both dates' departures, by that mode's own rules
/// (`trip_plan_departures`). `later` is empty with no timetable for its date.
pub fn merge_departures_across_midnight(
    earlier: Vec<SegmentResult>,
    later: Vec<SegmentResult>,
    page: &trip_plan_departures::Page,
) -> Vec<SegmentResult> {
    let later = shift_a_day(later);
    let mut merged = trip_plan_departures::merge_dates(earlier, &later, page);
    for (segment, second) in merged.iter_mut().zip(later) {
        segment.capped_by_max_changes |= second.capped_by_max_changes;
        segment.depart_after_min = min_some(segment.depart_after_min, second.depart_after_min);
        segment.arrive_by_min = segment.arrive_by_min.max(second.arrive_by_min);
        if segment.itineraries.is_empty() && segment.no_result_reason.is_none() {
            segment.no_result_reason = second.no_result_reason;
        }
    }
    merged
}

fn min_some(a: Option<u32>, b: Option<u32>) -> Option<u32> {
    match (a, b) {
        (Some(a), Some(b)) => Some(a.min(b)),
        (a, b) => a.or(b),
    }
}

#[cfg(test)]
mod tests {
    use super::super::trip_planning_itinerary::{OptionLabel, PlannedItinerary, label_options};
    use super::*;
    use chrono::{NaiveDate, NaiveTime};
    use std::collections::HashMap;

    fn leg(uid: &str, date: NaiveDate, dep: u32, arr: u32) -> PlannedLeg {
        let clock = |m: u32| NaiveTime::from_hms_opt((m % 1440) / 60, m % 60, 0).unwrap();
        PlannedLeg::Train {
            train_uid: uid.to_string(),
            service_date: date,
            origin_crs: None,
            destination_crs: None,
            scheduled_departure: clock(dep),
            scheduled_arrival: clock(arr),
            departure_day_offset: u8::from(dep >= 1440),
            arrival_day_offset: u8::from(arr >= 1440),
            working_departure: clock(dep),
            working_arrival: clock(arr),
            working_departure_day_offset: u8::from(dep >= 1440),
            working_arrival_day_offset: u8::from(arr >= 1440),
            booked_departure_platform: None,
            booked_arrival_platform: None,
            public_departure: None,
            public_arrival: None,
            public_departure_day_offset: None,
            public_arrival_day_offset: None,
            operator: None,
            headcode: None,
            service: crate::data::schedule_services::ServiceModeFields::default(),
            from_tiploc: String::new(),
            to_tiploc: String::new(),
            departure_min: dep,
            arrival_min: arr,
            live: None,
            transit: None,
        }
    }

    /// One itinerary riding `trains` (`(uid, dep, arr)`, minutes on its
    /// own service date `date`).
    fn itinerary(date: NaiveDate, trains: &[(&str, u32, u32)]) -> PlannedItinerary {
        let legs: Vec<PlannedLeg> = trains
            .iter()
            .map(|&(uid, dep, arr)| leg(uid, date, dep, arr))
            .collect();
        let (departure_min, arrival_min) = (trains[0].1, trains[trains.len() - 1].2);
        PlannedItinerary {
            operator_only: false,
            change_count: u32::try_from(legs.len()).unwrap() - 1,
            access_change_count: 0,
            legs,
            total_duration_minutes: arrival_min - departure_min,
            exceeds_recommended_changes: None,
            departure_min,
            arrival_min,
            arrival_tiploc: None,
            departure_tiploc: None,
            live_feasible: None,
            continues_previous_train: false,
            via_satisfied_by: Vec::new(),
            scheduled_only: None,
            alternative: None,
            labels: Vec::new(),
        }
    }

    fn plan(itineraries: Vec<PlannedItinerary>, arrive_by: Option<u32>) -> Vec<SegmentResult> {
        vec![SegmentResult {
            origin_crs: "ZOA".to_string(),
            destination_crs: "ZOB".to_string(),
            itineraries,
            capped_by_max_changes: false,
            depart_after_min: None,
            arrive_by_min: arrive_by,
            no_result_reason: None,
            reached: None,
        }]
    }

    fn d() -> NaiveDate {
        NaiveDate::from_ymd_opt(2026, 10, 23).unwrap()
    }

    fn d1() -> NaiveDate {
        NaiveDate::from_ymd_opt(2026, 10, 24).unwrap()
    }

    fn shape(segments: &[SegmentResult]) -> Vec<(u32, u32, u32)> {
        segments[0]
            .itineraries
            .iter()
            .map(|it| (it.change_count, it.departure_min, it.arrival_min))
            .collect()
    }

    #[test]
    fn arrive_by_takes_the_next_dates_train_when_it_leaves_later() {
        // By 00:40 on the 24th (1480 on the 23rd's clock): the 23rd's 23:30
        // (arriving 00:20) or the 24th's own 00:05 (arriving 00:35). The
        // 00:05 leaves later.
        let earlier = plan(vec![itinerary(d(), &[("LATE1", 1410, 1460)])], Some(1480));
        let later = plan(vec![itinerary(d1(), &[("EARLY1", 5, 35)])], Some(40));
        let merged =
            merge_across_midnight(earlier, later, TimeBound::ArriveBy(1480), "fastest", None);
        assert_eq!(shape(&merged), [(0, 1445, 1475)]);
        let PlannedLeg::Train {
            train_uid,
            service_date,
            departure_min,
            ..
        } = &merged[0].itineraries[0].legs[0]
        else {
            panic!("a train leg")
        };
        assert_eq!((train_uid.as_str(), *service_date), ("EARLY1", d1()));
        assert_eq!(*departure_min, 1445, "shifted onto the 23rd's clock");
        assert_eq!(merged[0].arrive_by_min, Some(1480));
    }

    #[test]
    fn depart_after_takes_the_earliest_arrival_from_either_date() {
        // After 00:10 on the 24th: the 23rd's 00:20 (+1) arrives 01:00;
        // the 24th's 00:15 arrives 00:50.
        let earlier = plan(vec![itinerary(d(), &[("LATE1", 1460, 1500)])], None);
        let later = plan(vec![itinerary(d1(), &[("EARLY1", 15, 50)])], None);
        let merged = merge_across_midnight(
            earlier,
            later,
            TimeBound::DepartAfter(1450),
            "fastest",
            None,
        );
        assert_eq!(shape(&merged), [(0, 1455, 1490)]);
    }

    #[test]
    fn one_side_empty_keeps_the_other_and_clears_the_reason() {
        let mut earlier = plan(Vec::new(), Some(1470));
        earlier[0].no_result_reason = Some(super::super::trip_planning_itinerary::NoResultReason {
            link_operators: Vec::new(),
            constraint: "arriveBy",
            values: vec!["00:30".to_string()],
            message: "none".to_string(),
        });
        let later = plan(vec![itinerary(d1(), &[("EARLY1", 5, 25)])], Some(30));
        let merged =
            merge_across_midnight(earlier, later, TimeBound::ArriveBy(1470), "fastest", None);
        assert_eq!(shape(&merged), [(0, 1445, 1465)]);
        assert!(merged[0].no_result_reason.is_none());
        // Both empty: the request date's own reason stays.
        let mut earlier = plan(Vec::new(), Some(1470));
        earlier[0].no_result_reason = Some(super::super::trip_planning_itinerary::NoResultReason {
            link_operators: Vec::new(),
            constraint: "arriveBy",
            values: Vec::new(),
            message: "none".to_string(),
        });
        let merged = merge_across_midnight(
            earlier,
            plan(Vec::new(), Some(30)),
            TimeBound::ArriveBy(1470),
            "fastest",
            None,
        );
        assert!(merged[0].itineraries.is_empty());
        assert_eq!(
            merged[0].no_result_reason.as_ref().map(|r| r.constraint),
            Some("arriveBy")
        );
    }

    #[test]
    fn options_keep_one_per_change_count_each_leaving_later() {
        // Arrive by 01:00 (+1): direct 23:00 (23rd); one change leaving
        // 23:40 (23rd); direct 00:10 (24th); one change 00:05 (24th) is
        // beaten by the direct 00:10, so it goes.
        let earlier = plan(
            vec![
                itinerary(d(), &[("D1", 1380, 1430)]),
                itinerary(d(), &[("C1", 1420, 1440), ("C2", 1445, 1490)]),
            ],
            Some(1500),
        );
        let later = plan(
            vec![
                itinerary(d1(), &[("D2", 10, 50)]),
                itinerary(d1(), &[("C3", 5, 20), ("C4", 25, 55)]),
            ],
            Some(60),
        );
        let merged =
            merge_across_midnight(earlier, later, TimeBound::ArriveBy(1500), "options", None);
        // The direct 00:10 (1450) is the latest with no change; nothing
        // with one change leaves later than it.
        assert_eq!(shape(&merged), [(0, 1450, 1490)]);
    }

    #[test]
    fn options_add_a_change_count_only_when_it_improves() {
        // Depart after 00:00 (+1): direct arrives 02:00 (24th); one change
        // arrives 01:00 (23rd) -- an improvement, so both.
        let earlier = plan(
            vec![itinerary(d(), &[("C1", 1445, 1460), ("C2", 1465, 1500)])],
            None,
        );
        let later = plan(vec![itinerary(d1(), &[("D1", 30, 120)])], None);
        let merged = merge_across_midnight(
            earlier,
            later,
            TimeBound::DepartAfter(1440),
            "options",
            None,
        );
        assert_eq!(shape(&merged), [(0, 1470, 1560), (1, 1445, 1500)]);
    }

    #[test]
    fn identical_journeys_are_kept_once() {
        // A walk-free identical itinerary from both sides (same legs, same
        // times once shifted) appears once.
        let same = itinerary(d1(), &[("X1", 1450, 1470)]);
        let mut shifted_back = same.clone();
        shifted_back.departure_min -= DAY_MIN;
        shifted_back.arrival_min -= DAY_MIN;
        if let PlannedLeg::Train {
            departure_min,
            arrival_min,
            ..
        } = &mut shifted_back.legs[0]
        {
            *departure_min -= DAY_MIN;
            *arrival_min -= DAY_MIN;
        }
        let merged = merge_across_midnight(
            plan(vec![same], None),
            plan(vec![shifted_back], None),
            TimeBound::DepartAfter(1440),
            "options",
            None,
        );
        assert_eq!(merged[0].itineraries.len(), 1);
    }

    /// No stop needs time to change.
    fn no_changes() -> InterchangeData {
        InterchangeData {
            station_of_crs: HashMap::new(),
            modal_change: schedule_query::ModalChangeBuffer::default(),
            change_time_by_tiploc: HashMap::new(),
            tiploc_to_crs: HashMap::new(),
            crs_to_tiplocs: HashMap::new(),
            fixed_links_from_crs: HashMap::new(),
        }
    }

    fn asked(count: usize, interchange: &InterchangeData) -> Fill<'_> {
        Fill {
            count,
            interchange,
            change_extra_minutes: 0,
        }
    }

    /// The options of the two dates' `plan`s, five at most: each one's trains
    /// and why it is there.
    fn five(
        earlier: Vec<SegmentResult>,
        later: Vec<SegmentResult>,
    ) -> Vec<(String, Option<AlternativeKind>)> {
        let none = no_changes();
        let merged = merge_across_midnight(
            earlier,
            later,
            TimeBound::DepartAfter(1430),
            "options",
            Some(asked(5, &none)),
        );
        journeys(&merged)
            .iter()
            .map(|journey| {
                let uids: Vec<&str> = rides_of(journey).iter().map(|ride| ride.uid).collect();
                (
                    uids.join("+"),
                    journey[0].alternative.as_ref().map(|a| a.kind),
                )
            })
            .collect()
    }

    fn other(code: &str) -> AlternativeKind {
        AlternativeKind::OtherOperator(
            schedule_query::OperatorId::from_atoc(code).expect("an operator"),
        )
    }

    /// THRU carries on through the waypoint for 90 minutes and ON takes 60, so
    /// VT runs the best option's longest ride and is no other operator.
    #[test]
    fn a_train_through_a_waypoint_is_one_ride_when_filling_too() {
        let two = |first: PlannedItinerary, mut second: PlannedItinerary| {
            second.continues_previous_train = true;
            let mut segments = plan(vec![first], None);
            segments.extend(plan(vec![second], None));
            segments
        };
        let mut second = itinerary(d(), &[("THRU", 1475, 1520), ("ON", 1530, 1590)]);
        for (leg, code) in second.legs.iter_mut().zip(["VT", "LM"]) {
            if let PlannedLeg::Train { operator, .. } = leg {
                *operator = Some(code.to_string());
            }
        }
        let earlier = two(
            run_by("VT", itinerary(d(), &[("THRU", 1430, 1475)])),
            second,
        );
        let next = |journey| marked(other("VT"), run_by("VT", journey));
        let later = two(
            next(itinerary(d1(), &[("NEXT", 10, 55)])),
            next(itinerary(d1(), &[("NEXT", 55, 170)])),
        );
        assert_eq!(
            five(earlier, later),
            [
                ("THRU+ON".to_string(), None),
                ("NEXT".to_string(), Some(AlternativeKind::NextDeparture)),
            ]
        );
    }

    /// The 23rd's best has a tight change, but the 24th's is the best of all
    /// and direct.
    #[test]
    fn more_time_to_change_is_for_the_merged_best() {
        let roomy = marked(
            AlternativeKind::MoreTimeToChange,
            itinerary(d(), &[("IN", 1430, 1450), ("ROOMY", 1470, 1530)]),
        );
        let tight = itinerary(d(), &[("IN", 1430, 1450), ("TIGHT", 1452, 1520)]);
        let earlier = plan(vec![tight, roomy], None);
        let kinds = |later: Vec<PlannedItinerary>| {
            let found = five(earlier.clone(), plan(later, None));
            let kinds: Vec<_> = found.into_iter().filter_map(|(_, kind)| kind).collect();
            kinds
        };
        assert_eq!(kinds(Vec::new()), [AlternativeKind::MoreTimeToChange]);
        let direct = itinerary(d1(), &[("DIRECT", 0, 65)]);
        assert!(!kinds(vec![direct]).contains(&AlternativeKind::MoreTimeToChange));
    }

    #[test]
    fn nothing_far_from_the_merged_best_fills_the_list() {
        let next = |journey| marked(AlternativeKind::NextDeparture, journey);
        let earlier = plan(vec![itinerary(d(), &[("BEST", 1430, 1490)])], None);
        let later = plan(
            vec![
                itinerary(d1(), &[("SOON", 220, 280)]),
                next(itinerary(d1(), &[("SLOW", 225, 320)])),
                next(itinerary(d1(), &[("FAR", 240, 300)])),
            ],
            None,
        );
        let names: Vec<String> = five(earlier, later)
            .into_iter()
            .map(|(name, _)| name)
            .collect();
        assert_eq!(names, ["BEST", "SOON"]);
    }

    /// LM's own option, leaving at `at`, beside `quick`, an LM train that
    /// arrives with the VT best and leaves at 1436.
    fn beside_a_better_one(
        quick: AlternativeKind,
        at: u32,
    ) -> Vec<(String, Option<AlternativeKind>)> {
        let earlier = plan(
            vec![
                run_by("VT", itinerary(d(), &[("BEST", 1430, 1490)])),
                marked(
                    other("LM"),
                    run_by("LM", itinerary(d(), &[("SLOWER", at, 1500)])),
                ),
                marked(
                    quick,
                    run_by("LM", itinerary(d(), &[("QUICK", 1436, 1490)])),
                ),
            ],
            None,
        );
        five(earlier, plan(Vec::new(), None))
    }

    /// LM is no other operator once its later train is the best, so its
    /// option stays only if it is a train after that one.
    #[test]
    fn a_later_train_that_beats_the_best_is_on_no_other_operator() {
        let next = AlternativeKind::NextDeparture;
        let best = [
            ("BEST".to_string(), None),
            ("QUICK".to_string(), Some(next)),
        ];
        assert_eq!(beside_a_better_one(next, 1432), best);
        let after = [&best[..], &[("SLOWER".to_string(), Some(next))]].concat();
        assert_eq!(beside_a_better_one(next, 1440), after);
    }

    /// QUICK leaves later than the best, and has time to change as well.
    #[test]
    fn more_time_to_change_goes_once_a_later_train_has_it() {
        let next = AlternativeKind::NextDeparture;
        let beside = |quick_in: u32, at: u32| {
            let trains = [("IN1", 1430, 1450), ("TIGHT", 1452, 1520)];
            let roomy = [("IN2", at, 1450), ("ROOMY", 1470, 1530)];
            let quick = [("IN3", 1436, quick_in), ("QUICK", 1455, 1520)];
            let earlier = plan(
                vec![
                    itinerary(d(), &trains),
                    marked(AlternativeKind::MoreTimeToChange, itinerary(d(), &roomy)),
                    marked(next, itinerary(d(), &quick)),
                ],
                None,
            );
            five(earlier, plan(Vec::new(), None))
        };
        let named = |name: &str, kind| (name.to_string(), kind);
        let best = [named("IN1+TIGHT", None), named("IN3+QUICK", Some(next))];
        assert_eq!(beside(1440, 1432), best);
        let after = [&best[..], &[named("IN2+ROOMY", Some(next))]].concat();
        assert_eq!(beside(1440, 1438), after);
        // Not when that one's change is tight too.
        let more = named("IN2+ROOMY", Some(AlternativeKind::MoreTimeToChange));
        assert_eq!(beside(1453, 1432), [best[0].clone(), more, best[1].clone()]);
    }

    #[test]
    fn a_route_that_ties_with_the_best_is_on_no_other_operator() {
        let route = AlternativeKind::Route;
        let best = [
            ("BEST".to_string(), None),
            ("QUICK".to_string(), Some(route)),
        ];
        assert_eq!(beside_a_better_one(route, 1432), best);
        let next = ("SLOWER".to_string(), Some(AlternativeKind::NextDeparture));
        let after = [&best[..], &[next]].concat();
        assert_eq!(beside_a_better_one(route, 1440), after);
    }

    fn marked(kind: AlternativeKind, mut journey: PlannedItinerary) -> PlannedItinerary {
        journey.alternative = Some(AlternativeRoute {
            via_crs: None,
            kind,
        });
        journey
    }

    fn run_by(code: &str, mut journey: PlannedItinerary) -> PlannedItinerary {
        for leg in &mut journey.legs {
            if let PlannedLeg::Train { operator, .. } = leg {
                *operator = Some(code.to_string());
            }
        }
        journey
    }

    /// It arrives with the best of its search and leaves later, so it is the
    /// fastest and no mere later train.
    #[test]
    fn a_later_train_that_is_the_fastest_is_labelled_as_that_only() {
        let next = |journey| marked(AlternativeKind::NextDeparture, journey);
        let labels = |time| {
            let other = match time {
                TimeBound::DepartAfter(_) => ("AFTER", 620, 730),
                TimeBound::ArriveBy(_) => ("BEFORE", 590, 690),
            };
            let mut segments = plan(
                vec![
                    itinerary(d(), &[("BEST", 600, 700)]),
                    next(itinerary(d(), &[("QUICK", 610, 700)])),
                    next(itinerary(d(), &[other])),
                ],
                None,
            );
            label_options(&mut segments, &no_changes(), time, None);
            let labels = segments[0].itineraries.iter().map(|it| it.labels.clone());
            labels.collect::<Vec<_>>()
        };
        assert_eq!(
            labels(TimeBound::DepartAfter(590)),
            [
                vec![],
                vec![OptionLabel::Fastest],
                vec![OptionLabel::LaterTrain]
            ]
        );
        assert_eq!(
            labels(TimeBound::ArriveBy(700)),
            [
                vec![],
                vec![OptionLabel::LeavesLatest],
                vec![OptionLabel::EarlierTrain]
            ]
        );
    }

    /// Each option's train, and why it is there.
    fn filled(count: usize, arrive_by: bool) -> Vec<(String, Option<AlternativeKind>)> {
        let next = AlternativeKind::NextDeparture;
        // On the 23rd's clock: VT 23:50, LM 23:55 and VT 00:20 of the 23rd,
        // LM 00:10, VT 00:15 and VT 00:40 of the 24th.
        let mut earlier = plan(
            vec![
                run_by("VT", itinerary(d(), &[("BEST", 1430, 1490)])),
                marked(
                    other("LM"),
                    run_by("LM", itinerary(d(), &[("RIVAL", 1435, 1510)])),
                ),
                marked(next, run_by("VT", itinerary(d(), &[("LATE", 1460, 1525)]))),
            ],
            None,
        );
        let mut later = plan(
            vec![
                run_by("LM", itinerary(d1(), &[("FIRST", 10, 75)])),
                marked(
                    other("VT"),
                    run_by("VT", itinerary(d1(), &[("SECOND", 15, 80)])),
                ),
                marked(next, run_by("VT", itinerary(d1(), &[("THIRD", 40, 100)]))),
            ],
            None,
        );
        if arrive_by {
            // There, the next departures are the ones before.
            for segment in earlier.iter_mut().chain(&mut later) {
                segment
                    .itineraries
                    .retain(|it| it.alternative.as_ref().is_none_or(|a| a.kind != next));
            }
        }
        let time = if arrive_by {
            TimeBound::ArriveBy(1545)
        } else {
            TimeBound::DepartAfter(1430)
        };
        merge_across_midnight(
            earlier,
            later,
            time,
            "options",
            Some(asked(count, &no_changes())),
        )[0]
        .itineraries
        .iter()
        .map(|it| {
            let PlannedLeg::Train { train_uid, .. } = &it.legs[0] else {
                panic!("a train leg")
            };
            (train_uid.clone(), it.alternative.as_ref().map(|a| a.kind))
        })
        .collect()
    }

    /// The 24th's own best is the next departure beside the 23rd's, and so is
    /// its "other operator", which is the 23rd's best one's.
    #[test]
    fn options_with_a_count_are_filled_from_both_dates() {
        let lm = schedule_query::OperatorId::from_atoc("LM").expect("an operator");
        let next = Some(AlternativeKind::NextDeparture);
        let all = [
            ("BEST".to_string(), None),
            (
                "RIVAL".to_string(),
                Some(AlternativeKind::OtherOperator(lm)),
            ),
            ("FIRST".to_string(), next),
            ("SECOND".to_string(), next),
            ("LATE".to_string(), next),
        ];
        for count in 1..=5 {
            assert_eq!(filled(count, false), all[..count], "{count}");
        }
    }

    /// Here the 24th's LM is the best, so the 23rd's own best and its LM are
    /// departures before it, and what arrives after it is left out.
    #[test]
    fn arrive_by_options_with_a_count_are_filled_with_the_ones_before() {
        let vt = schedule_query::OperatorId::from_atoc("VT").expect("an operator");
        let next = Some(AlternativeKind::NextDeparture);
        assert_eq!(
            filled(5, true),
            [
                ("FIRST".to_string(), None),
                (
                    "SECOND".to_string(),
                    Some(AlternativeKind::OtherOperator(vt))
                ),
                ("RIVAL".to_string(), next),
                ("BEST".to_string(), next),
            ]
        );
    }
}
