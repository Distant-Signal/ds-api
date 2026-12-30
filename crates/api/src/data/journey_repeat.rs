//! "Track this journey again" and "Move this journey": the same route on
//! another day or at another time, preferring the same trains
//! (`GET /Journeys/{id}/repeat`, `routes::journey_repeat`).
//!
//! The route is read from a revision of the journey: the last one made
//! before it started or broke, to track a journey again (what the traveller
//! planned, not what a break or a missed train made of it), or the latest revision, the
//! plan as it stands, to move a journey that hasn't started. From its legs
//! ([`shape`]):
//!
//! - the search runs from where the first train, or Tube, DLR or tram ride
//!   with a timetable link, is boarded to where the last one is left,
//!   through the stations its trains change at (planned `via` them first,
//!   then without them when that finds nothing, or, with a ride, none of
//!   the usual trains: [`Attempt::or_better`]);
//! - the train legs become a [`UsualItinerary`], so the choice is the plan
//!   sweep's (`regular_plan::choose`): the same trains, else the same
//!   operator within 5 minutes of the first train's time, else the
//!   earliest arrival ([`pick`]);
//! - the untracked legs before that and after it (a walk or a bus to the
//!   station, a Tube ride with no timetable link) are kept, moved by as much
//!   as the ride next to them moved ([`with_untracked`]). A walk between two
//!   platforms of a station that was saved without their codes gets them
//!   where they are known ([`Shape::name_platforms`]).
//!
//! A journey with such a ride (or from a regular journey planned with
//! `transit=true`) is planned with the Tube, DLR and tram timetables
//! ([`Shape::transit`]); any other is planned with trains, as before. With
//! them, the usual trains are also looked for near their own time, last
//! night's service date is searched in the small hours
//! ([`NIGHT_ENDS_MINUTE`]), and a way the wrong side of the night is no
//! answer ([`after_the_night`]).
//!
//! A journey with an Irish train (there is no Irish timetable to plan
//! from), a stop of over [`WAYPOINT_DWELL_MINUTES`] between two rides (a
//! waypoint visit, which a plan from A to B would leave out), a train leg
//! with no train or no stations, or neither a train nor a ride with its
//! timetable link (a bus or a walk has no timetable to plan from) is
//! [`Unsupported`]. With such rides and no train there is no usual train to
//! look for: the choice is the way that arrives first.

use std::collections::HashMap;

use chrono::{DateTime, Duration, NaiveDate, NaiveTime, Timelike, Utc};
use ds_store::station_groups::StationGroups;
use serde::Serialize;
use sqlx::PgPool;

use crate::data::journeys::{LEG_KIND_TRAIN, LEG_KIND_UNTRACKED};
use crate::data::regular_journeys::{UsualItinerary, UsualItineraryLeg};
use crate::data::regular_plan::{self, ChoiceReason, PlanLeg, PlanOption};

/// A stop between two trains longer than this is a waypoint visit: the
/// journey is [`Unsupported::Waypoints`].
pub const WAYPOINT_DWELL_MINUTES: i64 = 120;

/// How long after the time asked for a way may leave whatever the hour; one
/// later than this can be the wrong side of the night ([`after_the_night`]).
pub const REPEAT_WITHIN_MINUTES: i64 = 120;

/// The clock minute (04:00) before which last night's service date, whose
/// late trains and Tubes are still running, is searched too.
pub const NIGHT_ENDS_MINUTE: u32 = 4 * 60;

/// How long planning with the first of two routes may have taken for the
/// second to be tried too.
pub const SECOND_ATTEMPT_WITHIN: std::time::Duration = std::time::Duration::from_secs(2);

/// Which plan of the journey to read.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Basis {
    /// The plan as it was last chosen before the journey started or broke:
    /// tracking the journey again.
    Booked,
    /// The latest revision, the plan as it stands: moving the journey.
    Current,
}

/// One leg of the revision read.
#[derive(Debug, Clone, PartialEq, Eq, sqlx::FromRow)]
pub struct SourceLeg {
    pub kind: String,
    pub train_uid: Option<String>,
    pub service_date: NaiveDate,
    pub atoc_code: Option<String>,
    pub origin_crs: Option<String>,
    pub destination_crs: Option<String>,
    pub booked_departure: Option<DateTime<Utc>>,
    pub booked_arrival: Option<DateTime<Utc>>,
    pub transit_mode: Option<String>,
    pub origin_place: Option<String>,
    pub destination_place: Option<String>,
    pub line_name: Option<String>,
    pub planned_departure: Option<DateTime<Utc>>,
    pub planned_arrival: Option<DateTime<Utc>>,
    pub origin_stop_id: Option<String>,
    pub destination_stop_id: Option<String>,
    pub transit_network: Option<String>,
}

/// The legs of the journey's last revision made while planning it
/// ([`Basis::Booked`]) or its latest one ([`Basis::Current`]), in order. Empty
/// when it has none.
pub async fn source_legs(
    pool: &PgPool,
    journey_id: i64,
    basis: Basis,
) -> anyhow::Result<Vec<SourceLeg>> {
    Ok(sqlx::query_as(&format!(
        "SELECT l.kind, l.train_uid, l.service_date, l.atoc_code, l.origin_crs, \
                l.destination_crs, l.booked_departure, l.booked_arrival, l.transit_mode, \
                l.origin_place, l.destination_place, l.line_name, l.planned_departure, \
                l.planned_arrival, l.origin_stop_id, l.destination_stop_id, l.transit_network \
         FROM journey_revision_legs l JOIN journey_revisions r ON r.id = l.revision_id \
         WHERE r.journey_id = $1 \
           AND r.revision_no = CASE WHEN $2 THEN {} \
                                    ELSE (SELECT MAX(revision_no) FROM journey_revisions \
                                          WHERE journey_id = $1) END \
         ORDER BY l.position",
        crate::data::journey_revisions::last_planned_sql("$1")
    ))
    .bind(journey_id)
    .bind(basis == Basis::Booked)
    .fetch_all(pool)
    .await?)
}

/// Why a journey can't be planned again.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, ts_rs::TS)]
#[serde(rename_all = "snake_case")]
#[ts(rename = "JourneyRepeatUnsupported")]
pub enum Unsupported {
    /// An Irish train: there is no Irish timetable to plan from.
    Irish,
    /// It starts or ends at a Tube, DLR or tram stop whose timetable isn't
    /// available any more.
    Transit,
    /// A waypoint visit between two rides, or a regular journey planned
    /// with waypoints.
    Waypoints,
    /// No train, nor a Tube, DLR or tram ride with its timetable; a train
    /// leg with no train or no stations, a ride with no times, or a journey
    /// back to where it started.
    Incomplete,
}

/// Why there is no timetable for a day.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, ts_rs::TS)]
#[serde(rename_all = "snake_case")]
#[ts(rename = "MissingTimetableReason")]
pub enum MissingReason {
    /// It doesn't go as far as that day yet: an earlier one may do.
    NotOutYet,
    /// Its last day is before today, and there is no newer one.
    Ended,
    /// There is none, or it has nothing on that day but has later ones.
    Absent,
}

/// Why a timetable whose last day is `last` (`None`: there is none) doesn't
/// have `date`, which it doesn't.
pub fn missing_reason(last: Option<NaiveDate>, date: NaiveDate, today: NaiveDate) -> MissingReason {
    match last {
        Some(last) if last < today => MissingReason::Ended,
        Some(last) if last < date => MissingReason::NotOutYet,
        _ => MissingReason::Absent,
    }
}

/// The route [`shape`] reads from a journey's legs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Shape {
    /// A station's CRS, or a transit stop's id.
    pub origin: String,
    pub destination: String,
    /// The stations the trains change at, in order.
    pub vias: Vec<String>,
    /// Every station a train is boarded at or left, in order, without the
    /// journey's own ends.
    pub stations: Vec<String>,
    /// The networks of the timetabled rides.
    pub networks: Vec<String>,
    /// The untracked legs before the first ride planned, and after the last.
    pub leading: Vec<SourceLeg>,
    pub trailing: Vec<SourceLeg>,
    /// The first ride's planned departure, and the last one's planned
    /// arrival (a train's booked times).
    pub first_departure: DateTime<Utc>,
    pub last_arrival: Option<DateTime<Utc>>,
    /// Its changes between trains and timetabled rides, as the trip planner
    /// counts them.
    pub change_count: u32,
    /// Whether to plan with the Tube, DLR and tram timetables.
    pub transit: bool,
    /// How long after the first ride the first train left: 0 when that is
    /// the first ride, or there is no train.
    pub first_train_after: Duration,
    /// The train legs as the plan sweep's usual itinerary; none when the
    /// journey has only rides.
    pub usual: UsualItinerary,
}

impl Shape {
    /// Puts the codes in a kept walk between two platforms of a station (St
    /// Pancras's `SPL` and `STP`) that was saved before DS-1267 with one name
    /// at both ends, or a bare code at the end no train called at. Such a walk
    /// is next to a train, which has the code of one end.
    pub async fn name_platforms(&mut self, pool: &PgPool) {
        let groups = crate::data::crs_groups::current();
        let mut codes: Vec<String> = [
            (&self.origin, self.leading.last()),
            (&self.destination, self.trailing.first()),
        ]
        .into_iter()
        .filter(|(near, leg)| regular_plan::is_crs(near) && leg.is_some_and(is_plain_walk))
        .flat_map(|(near, leg)| {
            let places = leg.map(|leg| [leg.origin_place.clone(), leg.destination_place.clone()]);
            platforms_of(&groups, near)
                .into_iter()
                .chain(places.into_iter().flatten().flatten())
        })
        .filter(|code| regular_plan::is_crs(code))
        .collect();
        codes.sort_unstable();
        codes.dedup();
        if codes.is_empty() {
            return;
        }
        let names = crate::data::journey_alternatives::station_names(pool, &codes).await;
        self.name_platforms_in(&groups, &names);
    }

    fn name_platforms_in(&mut self, groups: &StationGroups, names: &HashMap<String, String>) {
        if let Some(leg) = self.leading.last_mut().filter(|leg| is_plain_walk(leg))
            && let Some((near, far)) = platform_ends(
                &self.origin,
                leg.destination_place.as_deref(),
                leg.origin_place.as_deref(),
                groups,
                names,
            )
        {
            (leg.origin_place, leg.destination_place) = (Some(far), Some(near));
        }
        if let Some(leg) = self.trailing.first_mut().filter(|leg| is_plain_walk(leg))
            && let Some((near, far)) = platform_ends(
                &self.destination,
                leg.origin_place.as_deref(),
                leg.destination_place.as_deref(),
                groups,
                names,
            )
        {
            (leg.origin_place, leg.destination_place) = (Some(near), Some(far));
        }
    }
}

/// A walk between places, not stops.
fn is_plain_walk(leg: &SourceLeg) -> bool {
    matches!(
        leg.transit_mode.as_deref(),
        None | Some("walk" | "transfer")
    ) && leg.origin_stop_id.is_none()
        && leg.destination_stop_id.is_none()
}

/// The codes of the station `code` is one of, itself included.
fn platforms_of(groups: &StationGroups, code: &str) -> Vec<String> {
    groups.expand(groups.group_of(code).unwrap_or(code))
}

/// The two ends, with their codes, of a walk between platforms of one station:
/// `near`, the place next to the train that called at `code`, and `far`. `None`
/// for any other walk, and for one whose far end could be more than one of the
/// station's codes.
fn platform_ends(
    code: &str,
    near: Option<&str>,
    far: Option<&str>,
    groups: &StationGroups,
    names: &HashMap<String, String>,
) -> Option<(String, String)> {
    let (near, far) = (near?, far?);
    let name = names.get(code)?;
    let is_other = |other: &str| other != code && names.get(other) == Some(name);
    if !near.eq_ignore_ascii_case(name) {
        return None;
    }
    let other = if far.eq_ignore_ascii_case(name) {
        let mut others = platforms_of(groups, code)
            .into_iter()
            .filter(|other| is_other(other));
        others.next().filter(|_| others.next().is_none())?
    } else if is_other(far) {
        far.to_owned()
    } else {
        return None;
    };
    Some((format!("{name} ({code})"), format!("{name} ({other})")))
}

fn crs(code: Option<&String>) -> Option<String> {
    code.map(|c| c.trim().to_ascii_uppercase())
        .filter(|c| !c.is_empty())
}

/// The London date and clock time of `at`.
pub fn london_clock(at: DateTime<Utc>) -> (NaiveDate, NaiveTime) {
    let local = common::zone::london_local(at);
    (
        local.date_naive(),
        NaiveTime::from_hms_opt(local.hour(), local.minute(), 0).unwrap_or_default(),
    )
}

/// `time` on `date` in London as an instant (the earlier one in the
/// repeated autumn hour, the hour after in the missing spring one).
pub fn london_instant(date: NaiveDate, time: NaiveTime) -> DateTime<Utc> {
    let local = date.and_time(time);
    common::zone::london_to_utc_gap_shifted(local).unwrap_or_else(|| local.and_utc())
}

/// The train legs (with their stations, `ends`) as the plan sweep's usual
/// itinerary: London clock times, days counted from `base_date`.
fn usual_itinerary(
    trains: &[&SourceLeg],
    ends: &[(String, String)],
    base_date: NaiveDate,
) -> UsualItinerary {
    UsualItinerary {
        legs: trains
            .iter()
            .zip(ends)
            .map(|(train, (origin, destination))| {
                let clock = |at: Option<DateTime<Utc>>| {
                    at.map(|at| {
                        let (date, time) = london_clock(at);
                        (
                            time,
                            i16::try_from((date - base_date).num_days()).unwrap_or(0),
                        )
                    })
                };
                let departs = clock(train.booked_departure);
                let arrives = clock(train.booked_arrival);
                UsualItineraryLeg {
                    kind: LEG_KIND_TRAIN.to_string(),
                    train_uid: train.train_uid.clone(),
                    service_date: None,
                    atoc_code: train.atoc_code.clone(),
                    origin_crs: Some(origin.clone()),
                    destination_crs: Some(destination.clone()),
                    departs: departs.map(|(time, _)| time),
                    departs_day_offset: departs.map_or(0, |(_, offset)| offset),
                    arrives: arrives.map(|(time, _)| time),
                    arrives_day_offset: arrives.map_or(0, |(_, offset)| offset),
                    transit_mode: None,
                    origin_name: None,
                    destination_name: None,
                    line_name: None,
                    minutes: None,
                }
            })
            .collect(),
    }
}

/// Whether `leg` is a Tube, DLR or tram ride that can be planned again: one
/// with its timetable link and both stops.
fn is_timetabled_ride(leg: &SourceLeg) -> bool {
    leg.kind == LEG_KIND_UNTRACKED
        && leg.transit_network.is_some()
        && leg.origin_stop_id.is_some()
        && leg.destination_stop_id.is_some()
}

/// A ride the search plans again: its place among the legs, and where and
/// when it is boarded and left.
struct Ride {
    index: usize,
    from: String,
    departure: DateTime<Utc>,
    to: String,
    arrival: Option<DateTime<Utc>>,
}

/// The trains and timetabled rides of `legs`, in order.
fn planned_rides(legs: &[SourceLeg]) -> Result<Vec<Ride>, Unsupported> {
    let mut rides: Vec<Ride> = Vec::new();
    for (index, leg) in legs.iter().enumerate() {
        let (from, to, departure, arrival) = if leg.kind == LEG_KIND_TRAIN {
            (
                crs(leg.origin_crs.as_ref()),
                crs(leg.destination_crs.as_ref()),
                leg.booked_departure,
                leg.booked_arrival,
            )
        } else if is_timetabled_ride(leg) {
            if leg.planned_arrival.is_none() {
                return Err(Unsupported::Incomplete);
            }
            (
                leg.origin_stop_id.clone(),
                leg.destination_stop_id.clone(),
                leg.planned_departure,
                leg.planned_arrival,
            )
        } else {
            continue;
        };
        let (Some(from), Some(to), Some(departure)) = (from, to, departure) else {
            return Err(Unsupported::Incomplete);
        };
        let dwell = Duration::minutes(WAYPOINT_DWELL_MINUTES);
        if rides
            .last()
            .and_then(|ride| ride.arrival)
            .is_some_and(|arrival| departure - arrival > dwell)
        {
            return Err(Unsupported::Waypoints);
        }
        rides.push(Ride {
            index,
            from,
            departure,
            to,
            arrival,
        });
    }
    Ok(rides)
}

/// The route of `legs` (see the module doc).
pub fn shape(legs: &[SourceLeg]) -> Result<Shape, Unsupported> {
    if legs.iter().any(|leg| {
        leg.train_uid
            .as_deref()
            .is_some_and(|uid| uid.get(..3).is_some_and(|p| p.eq_ignore_ascii_case("ie:")))
    }) {
        return Err(Unsupported::Irish);
    }
    let transit = legs.iter().any(is_timetabled_ride);
    let trains: Vec<&SourceLeg> = legs
        .iter()
        .filter(|leg| leg.kind == LEG_KIND_TRAIN)
        .collect();
    let mut ends = Vec::with_capacity(trains.len());
    for train in &trains {
        let (Some(origin), Some(destination)) = (
            crs(train.origin_crs.as_ref()),
            crs(train.destination_crs.as_ref()),
        ) else {
            return Err(Unsupported::Incomplete);
        };
        if train.train_uid.is_none() || train.booked_departure.is_none() {
            return Err(Unsupported::Incomplete);
        }
        ends.push((origin, destination));
    }
    let rides = planned_rides(legs)?;
    let (Some(first), Some(last)) = (rides.first(), rides.last()) else {
        return Err(Unsupported::Incomplete);
    };
    let (origin, destination) = (first.from.clone(), last.to.clone());
    if transit && origin == destination {
        return Err(Unsupported::Incomplete);
    }
    let untracked = |range: &[SourceLeg]| -> Result<Vec<SourceLeg>, Unsupported> {
        range
            .iter()
            .filter(|leg| leg.kind == LEG_KIND_UNTRACKED)
            .map(|leg| {
                if leg.planned_departure.is_some() && leg.planned_arrival.is_some() {
                    Ok(leg.clone())
                } else {
                    Err(Unsupported::Incomplete)
                }
            })
            .collect()
    };
    let leading = untracked(&legs[..first.index])?;
    let trailing = untracked(&legs[last.index + 1..])?;
    let between = |codes: Vec<&String>| -> Vec<String> {
        let mut codes: Vec<String> = codes
            .into_iter()
            .filter(|code| **code != origin && **code != destination)
            .cloned()
            .collect();
        codes.dedup();
        codes
    };
    let vias = between(
        ends.windows(2)
            .flat_map(|pair| [&pair[0].1, &pair[1].0])
            .collect(),
    );
    let stations = between(ends.iter().flat_map(|(from, to)| [from, to]).collect());
    let mut networks: Vec<String> = legs
        .iter()
        .filter(|leg| is_timetabled_ride(leg))
        .filter_map(|leg| leg.transit_network.clone())
        .collect();
    networks.sort();
    networks.dedup();
    // A ride first: the day asked for is that ride's, not the train's.
    let base_date = match trains.first() {
        Some(train) if !transit => train.service_date,
        _ => london_clock(first.departure).0,
    };
    let first_train = trains
        .first()
        .and_then(|train| train.booked_departure)
        .unwrap_or(first.departure);
    Ok(Shape {
        origin,
        destination,
        vias,
        stations,
        networks,
        leading,
        trailing,
        first_departure: first.departure,
        last_arrival: last.arrival,
        change_count: u32::try_from(rides.len()).map_or(u32::MAX, |rides| rides - 1),
        transit,
        first_train_after: first_train - first.departure,
        usual: usual_itinerary(&trains, &ends, base_date),
    })
}

/// The day to plan when none is asked for: today if the first ride's
/// clock time is still ahead today, else tomorrow.
pub fn default_date(time: NaiveTime, now: DateTime<Utc>) -> NaiveDate {
    let (today, _) = london_clock(now);
    if london_instant(today, time) > now {
        today
    } else {
        today + Duration::days(1)
    }
}

/// The usual itinerary for a search at `time`, the first ride's time having
/// been `original`, and the first train having left `first_train_after`
/// it. At another time the same trains are no longer what was asked for:
/// their UIDs are dropped, and "the same operator within 5 minutes" means
/// within 5 minutes of `time` and that gap.
pub fn usual_at(
    usual: &UsualItinerary,
    time: NaiveTime,
    original: NaiveTime,
    first_train_after: Duration,
) -> UsualItinerary {
    let mut usual = usual.clone();
    if time == original {
        return usual;
    }
    for leg in &mut usual.legs {
        leg.train_uid = None;
    }
    if let Some(first) = usual.legs.first_mut() {
        let (departs, seconds_over) = time.overflowing_add_signed(first_train_after);
        first.departs = Some(departs);
        first.departs_day_offset = i16::try_from(seconds_over / 86_400).unwrap_or(0);
    }
    usual
}

/// Whether a way that leaves at `departure` is the wrong side of the night
/// for someone who asked for `target`: over [`REPEAT_WITHIN_MINUTES`] later,
/// with the end of a night ([`NIGHT_ENDS_MINUTE`]) in between, or in the
/// night after. A long wait within one day is not: a rare service is still
/// the answer.
pub fn after_the_night(target: DateTime<Utc>, departure: DateTime<Utc>) -> bool {
    let day = |at| {
        let (date, time) = london_clock(at);
        if time.hour() * 60 + time.minute() < NIGHT_ENDS_MINUTE {
            date - Duration::days(1)
        } else {
            date
        }
    };
    let wait = departure - target;
    // From 04:00 to midnight is 20 hours.
    wait > Duration::minutes(REPEAT_WITHIN_MINUTES)
        && (day(departure) > day(target) || wait > Duration::hours(20))
}

/// The choice among `options` for a search from `target` on `date`: the
/// plan sweep's ([`regular_plan::choose`]), except that the target's best
/// and the alternatives never leave before `target` (the search starts
/// [`regular_plan::SAME_OPERATOR_WINDOW_MINUTES`] earlier, so that the
/// same operator's train a few minutes early is found). With
/// `not_after_the_night`, the choice is never one [`after_the_night`],
/// whatever the reason: the usual train may be the next night's. The
/// alternatives may be.
pub fn pick(
    usual: &UsualItinerary,
    date: NaiveDate,
    target: DateTime<Utc>,
    not_after_the_night: bool,
    options: &[PlanOption],
) -> Option<(usize, ChoiceReason, Vec<usize>)> {
    let subset = |indexes: &[usize]| subset(options, indexes);
    let soon = |index: &usize| {
        !(not_after_the_night && after_the_night(target, options[*index].departure))
    };
    let near: Vec<usize> = (0..options.len()).filter(soon).collect();
    let (choice, reason, _) =
        regular_plan::choose(Some(usual), "depart_after", date, &subset(&near))?;
    let choice = near[choice];
    let on_time: Vec<usize> = (0..options.len())
        .filter(|&index| options[index].departure >= target)
        .collect();
    let choice = if reason == ChoiceReason::Best {
        let near: Vec<usize> = on_time.iter().copied().filter(soon).collect();
        regular_plan::choose(None, "depart_after", date, &subset(&near))
            .map_or(choice, |(best, _, _)| near[best])
    } else {
        choice
    };
    let alternatives = alternatives(date, target, Some(choice), options);
    Some((choice, reason, alternatives))
}

fn subset(options: &[PlanOption], indexes: &[usize]) -> Vec<PlanOption> {
    indexes
        .iter()
        .map(|&index| options[index].clone())
        .collect()
}

/// The alternatives among `options` to `choice`, or all there is to offer
/// when [`pick`] made none: none leaves before `target`.
pub fn alternatives(
    date: NaiveDate,
    target: DateTime<Utc>,
    choice: Option<usize>,
    options: &[PlanOption],
) -> Vec<usize> {
    let rest: Vec<usize> = (0..options.len())
        .filter(|&index| options[index].departure >= target && Some(index) != choice)
        .collect();
    regular_plan::choose(None, "depart_after", date, &subset(options, &rest))
        .map(|(first, _, others)| {
            std::iter::once(first)
                .chain(others)
                .take(regular_plan::MAX_ALTERNATIVES)
                .map(|index| rest[index])
                .collect()
        })
        .unwrap_or_default()
}

/// The best way there found by one attempt: the choice, why, and the
/// alternatives, whole (with the shape's untracked legs), and what it was
/// planned via.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Attempt {
    pub reason: ChoiceReason,
    pub choice: PlanOption,
    pub alternatives: Vec<PlanOption>,
    pub via: Vec<String>,
}

/// Whether two options are the same way there: the same trains, whatever
/// the rides to and from them, or with no train the same option.
fn same_trains(a: &PlanOption, b: &PlanOption) -> bool {
    let trains = a.train_key();
    a == b || (!trains.is_empty() && trains == b.train_key())
}

/// Adds `option` to `found`, which has each set of trains once, leaving as
/// late as it was found to.
pub fn add_way(found: &mut Vec<PlanOption>, option: PlanOption) {
    match found.iter_mut().find(|seen| same_trains(seen, &option)) {
        Some(seen) if option.departure > seen.departure => *seen = option,
        Some(_) => {}
        None => found.push(option),
    }
}

impl Attempt {
    /// Whether to look at the way without the usual changes too: on a day a
    /// line is closed, going through them can be a long way round. Only for
    /// a journey with `transit`, when none of the usual trains was found,
    /// and while planning has not taken [`SECOND_ATTEMPT_WITHIN`] yet.
    pub fn look_on(&self, transit: bool, taken: std::time::Duration) -> bool {
        transit
            && self.reason == ChoiceReason::Best
            && !self.via.is_empty()
            && taken < SECOND_ATTEMPT_WITHIN
    }

    /// The better of two attempts: the usual trains, else the same
    /// operator, else the best, and of two alike the one that arrives
    /// first. The other's choice becomes its first alternative.
    #[must_use]
    pub fn or_better(self, other: Self) -> Self {
        let rank = |attempt: &Self| {
            let reason = match attempt.reason {
                ChoiceReason::Usual => 0,
                ChoiceReason::SameOperator => 1,
                ChoiceReason::Best => 2,
            };
            (reason, attempt.choice.arrival)
        };
        let (mut kept, left) = if rank(&other) < rank(&self) {
            (other, self)
        } else {
            (self, other)
        };
        if !same_trains(&kept.choice, &left.choice) {
            kept.alternatives
                .retain(|option| !same_trains(option, &left.choice));
            kept.alternatives.insert(0, left.choice);
            kept.alternatives.truncate(regular_plan::MAX_ALTERNATIVES);
        }
        kept
    }
}

/// Whether a limit on changes is worth naming beside the answer: it left out
/// (`left_out`) a way that arrives before `shown`, or as early and leaves later.
/// With nothing shown, that it left out every way there: none is within it.
///
/// A way left out may leave a few minutes before the time asked for, as the
/// search does. The searches after it have the limit, so it is the only sign
/// of what they left out.
pub fn limit_matters(
    left_out: &[PlanOption],
    shown: Option<&PlanOption>,
    any_within: bool,
) -> bool {
    let rank = |way: &PlanOption| (way.arrival, std::cmp::Reverse(way.departure));
    match shown {
        Some(shown) => left_out.iter().any(|way| rank(way) < rank(shown)),
        None => !any_within && !left_out.is_empty(),
    }
}

fn shifted(leg: &SourceLeg, by: Duration) -> PlanLeg {
    PlanLeg::Untracked {
        transit_mode: leg
            .transit_mode
            .clone()
            .unwrap_or_else(|| "walk".to_string()),
        origin_name: leg.origin_place.clone(),
        destination_name: leg.destination_place.clone(),
        line_name: leg.line_name.clone(),
        origin_stop_id: leg.origin_stop_id.clone(),
        destination_stop_id: leg.destination_stop_id.clone(),
        planned_departure: leg.planned_departure.unwrap_or_default() + by,
        planned_arrival: leg.planned_arrival.unwrap_or_default() + by,
        // A ride with its timetable link is planned again, never kept.
        transit_network: None,
        transit_line_id: None,
        headsign: None,
    }
}

/// `option` with the shape's untracked legs around it: the leading ones
/// moved by as much as the first train's departure moved, the trailing
/// ones by as much as the last train's arrival moved (else the first
/// train's move). Planned with transit, they move with the whole option,
/// which may start or end with a Tube ride or a walk.
pub fn with_untracked(shape: &Shape, option: PlanOption) -> PlanOption {
    let trains = || {
        option.legs.iter().filter_map(|leg| match leg {
            PlanLeg::Train {
                departure, arrival, ..
            } => Some((*departure, *arrival)),
            PlanLeg::Untracked { .. } => None,
        })
    };
    let (first_departure, arrival) = if shape.transit {
        (option.departure, Some(option.arrival))
    } else {
        let Some((first_departure, _)) = trains().next() else {
            return option;
        };
        (first_departure, trains().next_back().map(|(_, at)| at))
    };
    let lead_by = first_departure - shape.first_departure;
    let trail_by = match (arrival, shape.last_arrival) {
        (Some(arrival), Some(original)) => arrival - original,
        _ => lead_by,
    };
    let legs: Vec<PlanLeg> = shape
        .leading
        .iter()
        .map(|leg| shifted(leg, lead_by))
        .chain(option.legs)
        .chain(shape.trailing.iter().map(|leg| shifted(leg, trail_by)))
        .collect();
    let leg_times = |leg: &PlanLeg| match leg {
        PlanLeg::Train {
            departure, arrival, ..
        } => (*departure, *arrival),
        PlanLeg::Untracked {
            planned_departure,
            planned_arrival,
            ..
        } => (*planned_departure, *planned_arrival),
    };
    PlanOption {
        departure: legs
            .first()
            .map_or(option.departure, |leg| leg_times(leg).0),
        arrival: legs.last().map_or(option.arrival, |leg| leg_times(leg).1),
        change_count: option.change_count,
        legs,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const DATE: (i32, u32, u32) = (2099, 6, 17);

    fn date() -> NaiveDate {
        NaiveDate::from_ymd_opt(DATE.0, DATE.1, DATE.2).unwrap()
    }

    /// `h:m` London (BST) on `date`.
    fn at_on(date: NaiveDate, h: u32, m: u32) -> DateTime<Utc> {
        london_instant(date, NaiveTime::from_hms_opt(h, m, 0).unwrap())
    }

    fn at(h: u32, m: u32) -> DateTime<Utc> {
        at_on(date(), h, m)
    }

    fn train(
        uid: &str,
        op: &str,
        from: &str,
        to: &str,
        dep: (u32, u32),
        arr: (u32, u32),
    ) -> SourceLeg {
        SourceLeg {
            kind: "train".to_string(),
            train_uid: Some(uid.to_string()),
            service_date: date(),
            atoc_code: Some(op.to_string()),
            origin_crs: Some(from.to_string()),
            destination_crs: Some(to.to_string()),
            booked_departure: Some(at(dep.0, dep.1)),
            booked_arrival: Some(at(arr.0, arr.1)),
            transit_mode: None,
            origin_place: None,
            destination_place: None,
            line_name: None,
            planned_departure: None,
            planned_arrival: None,
            origin_stop_id: None,
            destination_stop_id: None,
            transit_network: None,
        }
    }

    fn walk(from: &str, to: &str, dep: (u32, u32), arr: (u32, u32)) -> SourceLeg {
        SourceLeg {
            kind: "untracked".to_string(),
            train_uid: None,
            atoc_code: None,
            origin_crs: None,
            destination_crs: None,
            booked_departure: None,
            booked_arrival: None,
            transit_mode: Some("bus".to_string()),
            origin_place: Some(from.to_string()),
            destination_place: Some(to.to_string()),
            planned_departure: Some(at(dep.0, dep.1)),
            planned_arrival: Some(at(arr.0, arr.1)),
            ..train("", "", "", "", (0, 0), (0, 0))
        }
    }

    fn two_legs() -> Vec<SourceLeg> {
        vec![
            walk("Home", "Woking", (7, 30), (7, 45)),
            train("W00001", "SW", "wok", "CLJ", (7, 50), (8, 15)),
            train("S00001", "SN", "CLJ", "VIC", (8, 22), (8, 30)),
            walk("Victoria", "Office", (8, 35), (8, 50)),
        ]
    }

    fn tube(from: &str, to: &str, dep: (u32, u32), arr: (u32, u32)) -> SourceLeg {
        SourceLeg {
            transit_mode: Some("tube".to_string()),
            line_name: Some("Victoria".to_string()),
            origin_stop_id: Some(from.to_string()),
            destination_stop_id: Some(to.to_string()),
            transit_network: Some("tfl".to_string()),
            ..walk("", "", dep, arr)
        }
    }

    const EUSTON: &str = "940GZZLUEUS";
    const VICTORIA: &str = "940GZZLUVIC";

    #[test]
    fn a_shape_with_rides_runs_from_the_first_to_the_last() {
        let to_train = train("G00001", "SN", "VIC", "BTN", (8, 30), (9, 30));
        let from_train = train("W00001", "LN", "MKC", "EUS", (7, 0), (7, 35));
        let ride = tube(EUSTON, VICTORIA, (7, 45), (7, 55));

        let first = shape(&[
            walk("Home", "Euston", (7, 30), (7, 40)),
            ride.clone(),
            to_train.clone(),
            walk("Brighton", "Office", (9, 35), (9, 50)),
        ])
        .unwrap();
        assert_eq!(
            (first.origin.as_str(), first.destination.as_str()),
            (EUSTON, "BTN")
        );
        assert!(first.transit && first.vias.is_empty());
        assert_eq!((first.leading.len(), first.trailing.len()), (1, 1));
        assert_eq!(first.first_departure, at(7, 45));
        assert_eq!(first.first_train_after, Duration::minutes(45));

        let last = shape(&[from_train.clone(), ride.clone()]).unwrap();
        assert_eq!(
            (last.origin.as_str(), last.destination.as_str()),
            ("MKC", VICTORIA)
        );
        assert_eq!(last.last_arrival, Some(at(7, 55)));
        assert_eq!(last.first_train_after, Duration::zero());

        let middle = shape(&[from_train.clone(), ride.clone(), to_train.clone()]).unwrap();
        assert_eq!(
            (middle.origin.as_str(), middle.destination.as_str()),
            ("MKC", "BTN")
        );
        assert_eq!(middle.vias, ["EUS", "VIC"]);
        assert!(middle.leading.is_empty() && middle.trailing.is_empty());

        // With no timetable link it is kept, as a bus is.
        let mut plain = ride.clone();
        plain.transit_network = None;
        let kept = shape(&[plain, to_train.clone()]).unwrap();
        assert!(!kept.transit);
        assert_eq!((kept.origin.as_str(), kept.leading.len()), ("VIC", 1));

        // With no train there are no usual ones to look for.
        let alone = shape(&[
            walk("Home", "Euston", (7, 30), (7, 40)),
            ride.clone(),
            tube(VICTORIA, "940GZZLUGPK", (8, 0), (8, 2)),
        ])
        .unwrap();
        assert_eq!(
            (alone.origin.as_str(), alone.destination.as_str()),
            (EUSTON, "940GZZLUGPK")
        );
        assert!(alone.transit && alone.usual.legs.is_empty());
        assert!(alone.vias.is_empty() && alone.stations.is_empty());
        assert_eq!((alone.leading.len(), alone.networks.len()), (1, 1));
        assert_eq!(alone.first_departure, at(7, 45));
        assert_eq!(alone.last_arrival, Some(at(8, 2)));
        // A bus or a walk alone has no timetable to plan from.
        assert_eq!(
            shape(&[walk("Home", "Euston", (7, 30), (7, 40))]),
            Err(Unsupported::Incomplete)
        );
        // Out and back.
        assert_eq!(
            shape(&[
                ride.clone(),
                train("G00001", "SN", "VIC", "CLJ", (8, 0), (8, 6)),
                train("G00002", "SN", "CLJ", "VIC", (8, 20), (8, 26)),
                tube(VICTORIA, EUSTON, (8, 35), (8, 45)),
            ]),
            Err(Unsupported::Incomplete)
        );
        // Two hours at Victoria is a visit, after a ride too.
        assert_eq!(
            shape(&[ride, train("G00003", "SN", "VIC", "BTN", (9, 56), (11, 0))]),
            Err(Unsupported::Waypoints)
        );
    }

    #[test]
    fn a_timetable_is_missing_for_a_reason() {
        let day = |d| NaiveDate::from_ymd_opt(2026, 12, d).unwrap();
        let today = day(10);
        let why = |last, date| missing_reason(last, date, today);
        assert_eq!(why(Some(day(12)), day(13)), MissingReason::NotOutYet);
        assert_eq!(why(Some(today), day(11)), MissingReason::NotOutYet);
        assert_eq!(why(Some(day(9)), today), MissingReason::Ended);
        assert_eq!(why(Some(day(9)), day(20)), MissingReason::Ended);
        assert_eq!(why(Some(day(20)), day(12)), MissingReason::Absent);
        assert_eq!(why(None, day(12)), MissingReason::Absent);
    }

    #[test]
    fn a_ride_first_moves_the_trains_time_with_it() {
        let shape = shape(&[
            tube(EUSTON, VICTORIA, (23, 40), (23, 50)),
            SourceLeg {
                service_date: date().succ_opt().unwrap(),
                booked_departure: Some(at_on(date().succ_opt().unwrap(), 0, 10)),
                booked_arrival: Some(at_on(date().succ_opt().unwrap(), 1, 10)),
                ..train("G00001", "SN", "VIC", "BTN", (0, 0), (0, 0))
            },
        ])
        .unwrap();
        // Days are counted from the ride's.
        let clock = |h, m| NaiveTime::from_hms_opt(h, m, 0).unwrap();
        assert_eq!(shape.usual.legs[0].departs_day_offset, 1);
        let at_time = |time| {
            let first = usual_at(&shape.usual, time, clock(23, 40), shape.first_train_after)
                .legs
                .remove(0);
            (first.departs.unwrap(), first.departs_day_offset)
        };
        assert_eq!(at_time(clock(23, 40)), (clock(0, 10), 1));
        assert_eq!(at_time(clock(23, 35)), (clock(0, 5), 1));
        assert_eq!(at_time(clock(22, 0)), (clock(22, 30), 0));
    }

    fn plan_train(
        uid: &str,
        op: &str,
        from: &str,
        to: &str,
        dep: DateTime<Utc>,
        arr: DateTime<Utc>,
    ) -> PlanLeg {
        PlanLeg::Train {
            train_uid: uid.to_string(),
            service_date: common::zone::london_date(dep),
            origin_crs: Some(from.to_string()),
            origin_name: None,
            destination_crs: Some(to.to_string()),
            destination_name: None,
            departure: dep,
            arrival: arr,
            operator: Some(op.to_string()),
            operator_name: None,
        }
    }

    fn option(legs: Vec<PlanLeg>) -> PlanOption {
        let times = |leg: &PlanLeg| match leg {
            PlanLeg::Train {
                departure, arrival, ..
            } => (*departure, *arrival),
            PlanLeg::Untracked { .. } => unreachable!(),
        };
        PlanOption {
            departure: times(&legs[0]).0,
            arrival: times(legs.last().unwrap()).1,
            change_count: u32::try_from(legs.len() - 1).unwrap(),
            legs,
        }
    }

    #[test]
    fn the_shape_runs_from_the_first_train_to_the_last_via_the_change() {
        let shape = shape(&two_legs()).unwrap();
        assert_eq!(
            (shape.origin.as_str(), shape.destination.as_str()),
            ("WOK", "VIC")
        );
        assert_eq!(shape.vias, ["CLJ"]);
        assert_eq!(shape.leading.len(), 1);
        assert_eq!(shape.trailing.len(), 1);
        assert_eq!(shape.first_departure, at(7, 50));
        assert_eq!(shape.last_arrival, Some(at(8, 30)));
        let uids: Vec<_> = shape
            .usual
            .legs
            .iter()
            .map(|leg| (leg.train_uid.clone().unwrap(), leg.departs.unwrap()))
            .collect();
        assert_eq!(
            uids,
            [
                (
                    "W00001".to_string(),
                    NaiveTime::from_hms_opt(7, 50, 0).unwrap()
                ),
                (
                    "S00001".to_string(),
                    NaiveTime::from_hms_opt(8, 22, 0).unwrap()
                ),
            ]
        );
        // A walk between stations is two vias, in order.
        let mut legs = two_legs();
        legs[2].origin_crs = Some("WIM".to_string());
        assert_eq!(super::shape(&legs).unwrap().vias, ["CLJ", "WIM"]);
    }

    #[test]
    fn irish_waypoint_and_incomplete_journeys_are_unsupported() {
        let mut irish = two_legs();
        irish[1].train_uid = Some("ie:A120".to_string());
        assert_eq!(shape(&irish), Err(Unsupported::Irish));
        let mut transit = two_legs();
        transit[3].transit_network = Some("metrolink".to_string());
        // Without its stops it can't be planned again, so it is kept.
        assert_eq!(shape(&transit).unwrap().trailing.len(), 1);
        // Three hours at Clapham Junction is a visit, not a change.
        let mut waypoint = two_legs();
        waypoint[2].booked_departure = Some(at(11, 16));
        assert_eq!(shape(&waypoint), Err(Unsupported::Waypoints));
        let mut no_train = two_legs();
        no_train[1].train_uid = None;
        no_train[1].booked_departure = None;
        assert_eq!(shape(&no_train), Err(Unsupported::Incomplete));
        assert_eq!(
            shape(&[walk("A", "B", (7, 0), (7, 10))]),
            Err(Unsupported::Incomplete)
        );
    }

    #[test]
    fn the_default_date_is_today_until_the_train_has_left() {
        let time = NaiveTime::from_hms_opt(7, 50, 0).unwrap();
        assert_eq!(default_date(time, at(7, 0)), date());
        assert_eq!(default_date(time, at(7, 50)), date().succ_opt().unwrap());
        assert_eq!(default_date(time, at(21, 0)), date().succ_opt().unwrap());
    }

    #[test]
    fn an_old_platform_walk_gets_the_codes_its_train_tells() {
        let groups = StationGroups::from_rows([
            ("STP", "STP", "public"),
            ("STP", "SPL", "member"),
            ("STP", "SPX", "member"),
            ("WIJ", "WIJ", "public"),
            ("WIJ", "WJL", "member"),
            ("WIJ", "WJH", "member"),
        ])
        .unwrap();
        let names: HashMap<String, String> = [
            ("STP", "St Pancras"),
            ("SPL", "St Pancras"),
            ("SPX", "St Pancras (Eurostar)"),
            ("WIJ", "Willesden Junction"),
            ("WJL", "Willesden Junction"),
            ("WJH", "Willesden Junction"),
            ("KGX", "Kings Cross"),
        ]
        .map(|(code, name)| (code.to_string(), name.to_string()))
        .into();
        // The ends of a walk before the train from `code`, and after one to it.
        let ends = |mode: &str, code: &str, from: &str, to: &str| {
            let on_foot = |from: &str, to: &str, dep, arr| SourceLeg {
                transit_mode: Some(mode.to_string()),
                ..walk(from, to, dep, arr)
            };
            let mut shape = shape(&[
                on_foot(to, from, (7, 0), (7, 10)),
                train("W00001", "SW", code, "CLJ", (7, 50), (8, 15)),
                train("S00001", "SN", "CLJ", code, (8, 22), (8, 30)),
                on_foot(from, to, (8, 35), (8, 45)),
            ])
            .unwrap();
            shape.name_platforms_in(&groups, &names);
            let places = |leg: &SourceLeg| {
                (
                    leg.origin_place.clone().unwrap(),
                    leg.destination_place.clone().unwrap(),
                )
            };
            let (before, after) = (places(&shape.leading[0]), places(&shape.trailing[0]));
            assert_eq!((&before.1, &before.0), (&after.0, &after.1));
            after
        };
        let pair = |from: &str, to: &str| (from.to_string(), to.to_string());
        let old = "St Pancras";
        for mode in ["walk", "transfer"] {
            for to in [old, "STP"] {
                assert_eq!(
                    ends(mode, "SPL", old, to),
                    pair("St Pancras (SPL)", "St Pancras (STP)")
                );
            }
            assert_eq!(
                ends(mode, "STP", old, old),
                pair("St Pancras (STP)", "St Pancras (SPL)")
            );
        }
        // A bare code says which of several; one name for three doesn't.
        let junction = "Willesden Junction";
        assert_eq!(
            ends("walk", "WIJ", junction, "WJH"),
            pair("Willesden Junction (WIJ)", "Willesden Junction (WJH)")
        );
        for (mode, code, from, to) in [
            ("walk", "WIJ", junction, junction),
            ("walk", "KGX", "Kings Cross", "Kings Cross"),
            ("walk", "SPL", old, "Kings Cross"),
            ("walk", "SPL", old, "KGX"),
            ("walk", "SPL", "Office", "Office"),
            ("bus", "SPL", old, old),
            ("walk", "SPL", "St Pancras (SPL)", "St Pancras (STP)"),
        ] {
            assert_eq!(ends(mode, code, from, to), pair(from, to), "{mode} {code}");
        }
    }

    #[test]
    fn the_untracked_legs_move_with_the_trains_next_to_them() {
        let shape = shape(&two_legs()).unwrap();
        let next = date().succ_opt().unwrap();
        // The next day, the first train 4 minutes later, the last arriving
        // 10 minutes later.
        let planned = option(vec![
            plan_train(
                "W00002",
                "SW",
                "WOK",
                "CLJ",
                at_on(next, 7, 54),
                at_on(next, 8, 19),
            ),
            plan_train(
                "S00002",
                "SN",
                "CLJ",
                "VIC",
                at_on(next, 8, 30),
                at_on(next, 8, 40),
            ),
        ]);
        let whole = with_untracked(&shape, planned);
        assert_eq!(whole.legs.len(), 4);
        let PlanLeg::Untracked {
            planned_departure,
            planned_arrival,
            transit_mode,
            ..
        } = &whole.legs[0]
        else {
            panic!("a leading leg");
        };
        assert_eq!(
            (*planned_departure, *planned_arrival),
            (at_on(next, 7, 34), at_on(next, 7, 49))
        );
        assert_eq!(transit_mode, "bus");
        let PlanLeg::Untracked {
            planned_departure,
            planned_arrival,
            ..
        } = &whole.legs[3]
        else {
            panic!("a trailing leg");
        };
        assert_eq!(
            (*planned_departure, *planned_arrival),
            (at_on(next, 8, 45), at_on(next, 9, 0))
        );
        assert_eq!(
            (whole.departure, whole.arrival),
            (at_on(next, 7, 34), at_on(next, 9, 0))
        );
    }

    fn one(uid: &str, op: &str, dep: (u32, u32), arr: (u32, u32)) -> PlanOption {
        option(vec![plan_train(
            uid,
            op,
            "WOK",
            "VIC",
            at(dep.0, dep.1),
            at(arr.0, arr.1),
        )])
    }

    fn usual() -> UsualItinerary {
        shape(&[train("W00002", "SW", "WOK", "VIC", (8, 12), (8, 45))])
            .unwrap()
            .usual
    }

    #[test]
    fn the_same_train_then_the_same_operator_then_the_best() {
        let target = at(8, 12);
        let options = vec![
            one("W00001", "SW", (8, 9), (8, 40)),
            one("W00002", "SW", (8, 12), (8, 45)),
            one("G00003", "GW", (8, 14), (8, 41)),
            one("W00004", "SW", (8, 40), (9, 10)),
        ];
        let (choice, reason, alternatives) =
            pick(&usual(), date(), target, false, &options).unwrap();
        assert_eq!((choice, reason), (1, ChoiceReason::Usual));
        // Never one leaving before the time asked for.
        assert_eq!(alternatives, [2, 3]);

        // The usual train doesn't run: SW's 08:09 is 3 minutes off.
        let without: Vec<_> = [0, 2, 3].map(|i| options[i].clone()).to_vec();
        let (choice, reason, alternatives) =
            pick(&usual(), date(), target, false, &without).unwrap();
        assert_eq!((choice, reason), (0, ChoiceReason::SameOperator));
        assert_eq!(alternatives, [1, 2]);

        // No SW train near: the earliest arrival from the time asked.
        let others: Vec<_> = [2, 3].map(|i| options[i].clone()).to_vec();
        let (choice, reason, alternatives) =
            pick(&usual(), date(), target, false, &others).unwrap();
        assert_eq!((choice, reason), (0, ChoiceReason::Best));
        assert_eq!(alternatives, [1]);
        assert!(pick(&usual(), date(), target, false, &[]).is_none());

        // At 23:50 a train after the night is no choice, the usual one
        // neither; it stays an alternative. By day a long wait is fine.
        let next = date() + Duration::days(1);
        let late = at(23, 50);
        let mut morning = one("W00002", "SW", (8, 12), (8, 45));
        morning.departure = at_on(next, 8, 12);
        morning.arrival = at_on(next, 8, 45);
        let mut night = one("G00003", "GW", (8, 9), (8, 50));
        night.departure = at_on(next, 0, 20);
        night.arrival = at_on(next, 9, 0);
        let options = [morning, night];
        let (choice, reason, alternatives) = pick(&usual(), date(), late, true, &options).unwrap();
        assert_eq!((choice, reason), (1, ChoiceReason::Best));
        assert_eq!(alternatives, [0]);
        assert!(pick(&usual(), date(), late, true, &options[..1]).is_none());
        // With no choice, what was found is still there to offer.
        assert_eq!(alternatives_to(None, late, &options[..1]), [0]);
        assert_eq!(
            alternatives_to(None, at_on(next, 8, 13), &options[..1]),
            [] as [usize; 0]
        );
        assert!(pick(&usual(), date(), late, false, &options[..1]).is_some());
    }

    #[test]
    fn the_limit_matters_for_a_faster_way_than_the_one_shown() {
        let shown = one("W00001", "SW", (7, 50), (8, 30));
        let faster = one("W00002", "SW", (7, 45), (8, 29));
        let leaves_later = one("W00003", "SW", (7, 51), (8, 30));
        let later = one("W00004", "SW", (8, 0), (8, 31));
        let matters =
            |way: &PlanOption| limit_matters(std::slice::from_ref(way), Some(&shown), true);
        assert!(matters(&faster));
        assert!(matters(&leaves_later));
        assert!(!matters(&shown));
        assert!(!matters(&later));
        assert!(!limit_matters(&[], Some(&shown), true));
        // With nothing to show, only when there is nothing within it either.
        assert!(limit_matters(std::slice::from_ref(&faster), None, false));
        assert!(!limit_matters(&[faster], None, true));
        assert!(!limit_matters(&[], None, false));
    }

    #[test]
    fn of_two_attempts_the_usual_way_wins_and_the_other_is_offered_first() {
        let attempt = |reason, uid: &str, arr: (u32, u32), others: &[&str]| Attempt {
            reason,
            choice: one(uid, "SW", (7, 50), arr),
            alternatives: others
                .iter()
                .map(|uid| one(uid, "SW", (8, 0), (9, 0)))
                .collect(),
            via: vec!["CLJ".to_string()],
        };
        let trains = |attempt: &Attempt| -> Vec<String> {
            std::iter::once(&attempt.choice)
                .chain(&attempt.alternatives)
                .map(|option| option.train_key()[0].0.clone())
                .collect()
        };
        let best = attempt(ChoiceReason::Best, "B", (8, 30), &["X", "Y"]);
        let quicker = attempt(ChoiceReason::Best, "Q", (8, 29), &["B", "Z"]);
        let level = attempt(ChoiceReason::Best, "L", (8, 30), &[]);
        let operator = attempt(ChoiceReason::SameOperator, "O", (8, 45), &["Z"]);
        let usual = attempt(ChoiceReason::Usual, "U", (8, 50), &[]);
        let better = |a: &Attempt, b: &Attempt| trains(&a.clone().or_better(b.clone()));
        assert_eq!(better(&best, &quicker), ["Q", "B", "Z"]);
        assert_eq!(better(&best, &level), ["B", "L", "X", "Y"]);
        assert_eq!(better(&best, &operator), ["O", "B", "Z"]);
        assert_eq!(better(&operator, &usual), ["U", "O"]);
        // The same trains again are not an alternative.
        assert_eq!(better(&best, &best), ["B", "X", "Y"]);
        let full = attempt(ChoiceReason::Best, "F", (8, 20), &["1", "2", "3", "4"]);
        assert_eq!(better(&best, &full), ["F", "B", "1", "2", "3"]);
    }

    #[test]
    fn a_way_found_twice_is_listed_once_with_the_later_ride() {
        let leaving = |uid: &str, dep: (u32, u32)| {
            let mut way = one(uid, "SW", (8, 40), (9, 10));
            way.departure = at(dep.0, dep.1);
            way
        };
        let without_train = |dep: (u32, u32)| {
            let mut way = leaving("X", dep);
            way.legs.clear();
            way
        };
        let mut found = Vec::new();
        for way in [
            leaving("A", (8, 0)),
            leaving("B", (8, 5)),
            // The same trains with a later ride, then an earlier one.
            leaving("A", (8, 10)),
            leaving("B", (8, 1)),
            // No train: only the very same option is the same way.
            without_train((8, 2)),
            without_train((8, 2)),
            without_train((8, 4)),
        ] {
            add_way(&mut found, way);
        }
        assert_eq!(
            found,
            [
                leaving("A", (8, 10)),
                leaving("B", (8, 5)),
                without_train((8, 2)),
                without_train((8, 4)),
            ]
        );
    }

    #[test]
    fn a_second_attempt_needs_a_ride_a_poor_first_one_and_time() {
        let soon = std::time::Duration::from_millis(1999);
        let attempt = |reason, via: &[&str]| Attempt {
            reason,
            choice: one("B", "SW", (7, 50), (8, 30)),
            alternatives: Vec::new(),
            via: via.iter().map(|code| (*code).to_string()).collect(),
        };
        let best = attempt(ChoiceReason::Best, &["CLJ"]);
        assert!(best.look_on(true, soon));
        assert!(!best.look_on(true, SECOND_ATTEMPT_WITHIN));
        assert!(!best.look_on(false, soon));
        assert!(!attempt(ChoiceReason::Best, &[]).look_on(true, soon));
        assert!(!attempt(ChoiceReason::Usual, &["CLJ"]).look_on(true, soon));
        assert!(!attempt(ChoiceReason::SameOperator, &["CLJ"]).look_on(true, soon));
    }

    fn alternatives_to(
        choice: Option<usize>,
        target: DateTime<Utc>,
        options: &[PlanOption],
    ) -> Vec<usize> {
        alternatives(date(), target, choice, options)
    }

    #[test]
    fn only_a_wait_through_the_night_is_too_long() {
        let next = date() + Duration::days(1);
        let day = |h, m| at_on(date(), h, m);
        let next = |h, m| at_on(next, h, m);
        for (target, departure, too_late) in [
            (day(9, 0), day(12, 10), false),
            (day(4, 0), day(23, 59), false),
            (day(22, 0), next(0, 30), false),
            (day(3, 30), day(5, 20), false),
            (day(0, 10), day(6, 0), true),
            (day(2, 30), day(5, 30), true),
            (day(22, 0), next(5, 30), true),
            // The same train a day on, at any hour.
            (day(0, 10), day(23, 50), true),
            (day(4, 10), next(3, 50), true),
            (day(12, 0), next(11, 50), true),
        ] {
            assert_eq!(
                after_the_night(target, departure),
                too_late,
                "{target} {departure}"
            );
        }
    }

    #[test]
    fn a_later_time_looks_for_the_operator_near_it() {
        let original = NaiveTime::from_hms_opt(8, 12, 0).unwrap();
        let no_gap = Duration::zero();
        assert_eq!(usual_at(&usual(), original, original, no_gap), usual());
        let later = usual_at(
            &usual(),
            NaiveTime::from_hms_opt(8, 40, 0).unwrap(),
            original,
            no_gap,
        );
        // The usual train itself, found from 08:35, is not what was asked.
        let options = vec![
            one("W00002", "SW", (8, 12), (8, 45)),
            one("G00003", "GW", (8, 38), (8, 59)),
            one("W00004", "SW", (8, 42), (9, 10)),
        ];
        let (choice, reason, _) = pick(&later, date(), at(8, 40), false, &options).unwrap();
        assert_eq!((choice, reason), (2, ChoiceReason::SameOperator));
    }
}

/// Pins [`london_clock`] and [`london_instant`] around both clock changes of
/// 2025 and 2026. Expected values come from the IANA rules via an unrelated
/// implementation.
#[cfg(test)]
mod dst_pinning_tests {
    use super::*;

    /// `(instant, London date, London time to the minute)`.
    #[rustfmt::skip]
    const CLOCK: &[(&str, &str, &str)] = &[
        ("2025-03-29T22:00:00Z", "2025-03-29", "22:00:00"),
        ("2025-03-29T23:00:00Z", "2025-03-29", "23:00:00"),
        ("2025-03-29T23:30:00Z", "2025-03-29", "23:30:00"),
        ("2025-03-30T00:00:00Z", "2025-03-30", "00:00:00"),
        ("2025-03-30T00:30:00Z", "2025-03-30", "00:30:00"),
        ("2025-03-30T00:59:00Z", "2025-03-30", "00:59:00"),
        ("2025-03-30T01:00:00Z", "2025-03-30", "02:00:00"),
        ("2025-03-30T01:01:00Z", "2025-03-30", "02:01:00"),
        ("2025-03-30T01:30:00Z", "2025-03-30", "02:30:00"),
        ("2025-03-30T01:59:00Z", "2025-03-30", "02:59:00"),
        ("2025-03-30T02:00:00Z", "2025-03-30", "03:00:00"),
        ("2025-03-30T02:30:00Z", "2025-03-30", "03:30:00"),
        ("2025-03-30T03:00:00Z", "2025-03-30", "04:00:00"),
        ("2025-03-30T12:00:00Z", "2025-03-30", "13:00:00"),
        ("2025-03-30T22:59:00Z", "2025-03-30", "23:59:00"),
        ("2025-03-30T23:00:00Z", "2025-03-31", "00:00:00"),
        ("2025-03-30T23:30:00Z", "2025-03-31", "00:30:00"),
        ("2025-03-31T00:30:00Z", "2025-03-31", "01:30:00"),
        ("2025-10-25T22:00:00Z", "2025-10-25", "23:00:00"),
        ("2025-10-25T23:00:00Z", "2025-10-26", "00:00:00"),
        ("2025-10-25T23:30:00Z", "2025-10-26", "00:30:00"),
        ("2025-10-26T00:00:00Z", "2025-10-26", "01:00:00"),
        ("2025-10-26T00:30:00Z", "2025-10-26", "01:30:00"),
        ("2025-10-26T00:59:00Z", "2025-10-26", "01:59:00"),
        ("2025-10-26T01:00:00Z", "2025-10-26", "01:00:00"),
        ("2025-10-26T01:01:00Z", "2025-10-26", "01:01:00"),
        ("2025-10-26T01:30:00Z", "2025-10-26", "01:30:00"),
        ("2025-10-26T01:59:00Z", "2025-10-26", "01:59:00"),
        ("2025-10-26T02:00:00Z", "2025-10-26", "02:00:00"),
        ("2025-10-26T02:30:00Z", "2025-10-26", "02:30:00"),
        ("2025-10-26T03:00:00Z", "2025-10-26", "03:00:00"),
        ("2025-10-26T12:00:00Z", "2025-10-26", "12:00:00"),
        ("2025-10-26T22:59:00Z", "2025-10-26", "22:59:00"),
        ("2025-10-26T23:00:00Z", "2025-10-26", "23:00:00"),
        ("2025-10-26T23:30:00Z", "2025-10-26", "23:30:00"),
        ("2025-10-27T00:30:00Z", "2025-10-27", "00:30:00"),
        ("2025-12-31T22:00:00Z", "2025-12-31", "22:00:00"),
        ("2025-12-31T22:59:00Z", "2025-12-31", "22:59:00"),
        ("2025-12-31T23:00:00Z", "2025-12-31", "23:00:00"),
        ("2025-12-31T23:30:00Z", "2025-12-31", "23:30:00"),
        ("2025-12-31T23:59:00Z", "2025-12-31", "23:59:00"),
        ("2026-01-01T00:00:00Z", "2026-01-01", "00:00:00"),
        ("2026-01-01T00:30:00Z", "2026-01-01", "00:30:00"),
        ("2026-01-01T00:59:00Z", "2026-01-01", "00:59:00"),
        ("2026-01-01T01:00:00Z", "2026-01-01", "01:00:00"),
        ("2026-01-01T01:30:00Z", "2026-01-01", "01:30:00"),
        ("2026-01-01T01:59:00Z", "2026-01-01", "01:59:00"),
        ("2026-01-01T02:00:00Z", "2026-01-01", "02:00:00"),
        ("2026-01-01T02:30:00Z", "2026-01-01", "02:30:00"),
        ("2026-01-15T22:00:00Z", "2026-01-15", "22:00:00"),
        ("2026-01-15T22:59:00Z", "2026-01-15", "22:59:00"),
        ("2026-01-15T23:00:00Z", "2026-01-15", "23:00:00"),
        ("2026-01-15T23:30:00Z", "2026-01-15", "23:30:00"),
        ("2026-01-15T23:59:00Z", "2026-01-15", "23:59:00"),
        ("2026-01-16T00:00:00Z", "2026-01-16", "00:00:00"),
        ("2026-01-16T00:30:00Z", "2026-01-16", "00:30:00"),
        ("2026-01-16T00:59:00Z", "2026-01-16", "00:59:00"),
        ("2026-01-16T01:00:00Z", "2026-01-16", "01:00:00"),
        ("2026-01-16T01:30:00Z", "2026-01-16", "01:30:00"),
        ("2026-01-16T01:59:00Z", "2026-01-16", "01:59:00"),
        ("2026-01-16T02:00:00Z", "2026-01-16", "02:00:00"),
        ("2026-01-16T02:30:00Z", "2026-01-16", "02:30:00"),
        ("2026-03-28T22:00:00Z", "2026-03-28", "22:00:00"),
        ("2026-03-28T23:00:00Z", "2026-03-28", "23:00:00"),
        ("2026-03-28T23:30:00Z", "2026-03-28", "23:30:00"),
        ("2026-03-29T00:00:00Z", "2026-03-29", "00:00:00"),
        ("2026-03-29T00:30:00Z", "2026-03-29", "00:30:00"),
        ("2026-03-29T00:59:00Z", "2026-03-29", "00:59:00"),
        ("2026-03-29T01:00:00Z", "2026-03-29", "02:00:00"),
        ("2026-03-29T01:01:00Z", "2026-03-29", "02:01:00"),
        ("2026-03-29T01:30:00Z", "2026-03-29", "02:30:00"),
        ("2026-03-29T01:59:00Z", "2026-03-29", "02:59:00"),
        ("2026-03-29T02:00:00Z", "2026-03-29", "03:00:00"),
        ("2026-03-29T02:30:00Z", "2026-03-29", "03:30:00"),
        ("2026-03-29T03:00:00Z", "2026-03-29", "04:00:00"),
        ("2026-03-29T12:00:00Z", "2026-03-29", "13:00:00"),
        ("2026-03-29T22:59:00Z", "2026-03-29", "23:59:00"),
        ("2026-03-29T23:00:00Z", "2026-03-30", "00:00:00"),
        ("2026-03-29T23:30:00Z", "2026-03-30", "00:30:00"),
        ("2026-03-30T00:30:00Z", "2026-03-30", "01:30:00"),
        ("2026-06-30T22:00:00Z", "2026-06-30", "23:00:00"),
        ("2026-06-30T22:59:00Z", "2026-06-30", "23:59:00"),
        ("2026-06-30T23:00:00Z", "2026-07-01", "00:00:00"),
        ("2026-06-30T23:30:00Z", "2026-07-01", "00:30:00"),
        ("2026-06-30T23:59:00Z", "2026-07-01", "00:59:00"),
        ("2026-07-01T00:00:00Z", "2026-07-01", "01:00:00"),
        ("2026-07-01T00:30:00Z", "2026-07-01", "01:30:00"),
        ("2026-07-01T00:59:00Z", "2026-07-01", "01:59:00"),
        ("2026-07-01T01:00:00Z", "2026-07-01", "02:00:00"),
        ("2026-07-01T01:30:00Z", "2026-07-01", "02:30:00"),
        ("2026-07-01T01:59:00Z", "2026-07-01", "02:59:00"),
        ("2026-07-01T02:00:00Z", "2026-07-01", "03:00:00"),
        ("2026-07-01T02:30:00Z", "2026-07-01", "03:30:00"),
        ("2026-07-15T22:00:00Z", "2026-07-15", "23:00:00"),
        ("2026-07-15T22:59:00Z", "2026-07-15", "23:59:00"),
        ("2026-07-15T23:00:00Z", "2026-07-16", "00:00:00"),
        ("2026-07-15T23:30:00Z", "2026-07-16", "00:30:00"),
        ("2026-07-15T23:59:00Z", "2026-07-16", "00:59:00"),
        ("2026-07-16T00:00:00Z", "2026-07-16", "01:00:00"),
        ("2026-07-16T00:30:00Z", "2026-07-16", "01:30:00"),
        ("2026-07-16T00:59:00Z", "2026-07-16", "01:59:00"),
        ("2026-07-16T01:00:00Z", "2026-07-16", "02:00:00"),
        ("2026-07-16T01:30:00Z", "2026-07-16", "02:30:00"),
        ("2026-07-16T01:59:00Z", "2026-07-16", "02:59:00"),
        ("2026-07-16T02:00:00Z", "2026-07-16", "03:00:00"),
        ("2026-07-16T02:30:00Z", "2026-07-16", "03:30:00"),
        ("2026-10-24T22:00:00Z", "2026-10-24", "23:00:00"),
        ("2026-10-24T23:00:00Z", "2026-10-25", "00:00:00"),
        ("2026-10-24T23:30:00Z", "2026-10-25", "00:30:00"),
        ("2026-10-25T00:00:00Z", "2026-10-25", "01:00:00"),
        ("2026-10-25T00:30:00Z", "2026-10-25", "01:30:00"),
        ("2026-10-25T00:59:00Z", "2026-10-25", "01:59:00"),
        ("2026-10-25T01:00:00Z", "2026-10-25", "01:00:00"),
        ("2026-10-25T01:01:00Z", "2026-10-25", "01:01:00"),
        ("2026-10-25T01:30:00Z", "2026-10-25", "01:30:00"),
        ("2026-10-25T01:59:00Z", "2026-10-25", "01:59:00"),
        ("2026-10-25T02:00:00Z", "2026-10-25", "02:00:00"),
        ("2026-10-25T02:30:00Z", "2026-10-25", "02:30:00"),
        ("2026-10-25T03:00:00Z", "2026-10-25", "03:00:00"),
        ("2026-10-25T12:00:00Z", "2026-10-25", "12:00:00"),
        ("2026-10-25T22:59:00Z", "2026-10-25", "22:59:00"),
        ("2026-10-25T23:00:00Z", "2026-10-25", "23:00:00"),
        ("2026-10-25T23:30:00Z", "2026-10-25", "23:30:00"),
        ("2026-10-26T00:30:00Z", "2026-10-26", "00:30:00"),
    ];

    /// `(date, London time, instant)`: a missing local time takes the reading
    /// an hour later, a repeated one its first reading.
    #[rustfmt::skip]
    const INSTANTS: &[(&str, &str, &str)] = &[
        ("2025-03-30", "00:00:00", "2025-03-30T00:00:00Z"),
        ("2025-03-30", "00:30:00", "2025-03-30T00:30:00Z"),
        ("2025-03-30", "00:59:00", "2025-03-30T00:59:00Z"),
        ("2025-03-30", "01:00:00", "2025-03-30T01:00:00Z"),
        ("2025-03-30", "01:01:00", "2025-03-30T01:01:00Z"),
        ("2025-03-30", "01:30:00", "2025-03-30T01:30:00Z"),
        ("2025-03-30", "01:59:00", "2025-03-30T01:59:00Z"),
        ("2025-03-30", "02:00:00", "2025-03-30T01:00:00Z"),
        ("2025-03-30", "02:01:00", "2025-03-30T01:01:00Z"),
        ("2025-03-30", "02:30:00", "2025-03-30T01:30:00Z"),
        ("2025-03-30", "03:00:00", "2025-03-30T02:00:00Z"),
        ("2025-03-29", "23:30:00", "2025-03-29T23:30:00Z"),
        ("2025-03-29", "23:59:00", "2025-03-29T23:59:00Z"),
        ("2025-10-26", "00:00:00", "2025-10-25T23:00:00Z"),
        ("2025-10-26", "00:30:00", "2025-10-25T23:30:00Z"),
        ("2025-10-26", "00:59:00", "2025-10-25T23:59:00Z"),
        ("2025-10-26", "01:00:00", "2025-10-26T00:00:00Z"),
        ("2025-10-26", "01:01:00", "2025-10-26T00:01:00Z"),
        ("2025-10-26", "01:30:00", "2025-10-26T00:30:00Z"),
        ("2025-10-26", "01:59:00", "2025-10-26T00:59:00Z"),
        ("2025-10-26", "02:00:00", "2025-10-26T02:00:00Z"),
        ("2025-10-26", "02:01:00", "2025-10-26T02:01:00Z"),
        ("2025-10-26", "02:30:00", "2025-10-26T02:30:00Z"),
        ("2025-10-26", "03:00:00", "2025-10-26T03:00:00Z"),
        ("2025-10-25", "23:30:00", "2025-10-25T22:30:00Z"),
        ("2025-10-25", "23:59:00", "2025-10-25T22:59:00Z"),
        ("2026-03-29", "00:00:00", "2026-03-29T00:00:00Z"),
        ("2026-03-29", "00:30:00", "2026-03-29T00:30:00Z"),
        ("2026-03-29", "00:59:00", "2026-03-29T00:59:00Z"),
        ("2026-03-29", "01:00:00", "2026-03-29T01:00:00Z"),
        ("2026-03-29", "01:01:00", "2026-03-29T01:01:00Z"),
        ("2026-03-29", "01:30:00", "2026-03-29T01:30:00Z"),
        ("2026-03-29", "01:59:00", "2026-03-29T01:59:00Z"),
        ("2026-03-29", "02:00:00", "2026-03-29T01:00:00Z"),
        ("2026-03-29", "02:01:00", "2026-03-29T01:01:00Z"),
        ("2026-03-29", "02:30:00", "2026-03-29T01:30:00Z"),
        ("2026-03-29", "03:00:00", "2026-03-29T02:00:00Z"),
        ("2026-03-28", "23:30:00", "2026-03-28T23:30:00Z"),
        ("2026-03-28", "23:59:00", "2026-03-28T23:59:00Z"),
        ("2026-10-25", "00:00:00", "2026-10-24T23:00:00Z"),
        ("2026-10-25", "00:30:00", "2026-10-24T23:30:00Z"),
        ("2026-10-25", "00:59:00", "2026-10-24T23:59:00Z"),
        ("2026-10-25", "01:00:00", "2026-10-25T00:00:00Z"),
        ("2026-10-25", "01:01:00", "2026-10-25T00:01:00Z"),
        ("2026-10-25", "01:30:00", "2026-10-25T00:30:00Z"),
        ("2026-10-25", "01:59:00", "2026-10-25T00:59:00Z"),
        ("2026-10-25", "02:00:00", "2026-10-25T02:00:00Z"),
        ("2026-10-25", "02:01:00", "2026-10-25T02:01:00Z"),
        ("2026-10-25", "02:30:00", "2026-10-25T02:30:00Z"),
        ("2026-10-25", "03:00:00", "2026-10-25T03:00:00Z"),
        ("2026-10-24", "23:30:00", "2026-10-24T22:30:00Z"),
        ("2026-10-24", "23:59:00", "2026-10-24T22:59:00Z"),
        ("2026-01-15", "00:00:00", "2026-01-15T00:00:00Z"),
        ("2026-01-15", "00:30:00", "2026-01-15T00:30:00Z"),
        ("2026-01-15", "01:30:00", "2026-01-15T01:30:00Z"),
        ("2026-01-15", "02:30:00", "2026-01-15T02:30:00Z"),
        ("2026-01-15", "08:22:00", "2026-01-15T08:22:00Z"),
        ("2026-01-15", "23:59:00", "2026-01-15T23:59:00Z"),
        ("2026-07-15", "00:00:00", "2026-07-14T23:00:00Z"),
        ("2026-07-15", "00:30:00", "2026-07-14T23:30:00Z"),
        ("2026-07-15", "01:30:00", "2026-07-15T00:30:00Z"),
        ("2026-07-15", "02:30:00", "2026-07-15T01:30:00Z"),
        ("2026-07-15", "08:22:00", "2026-07-15T07:22:00Z"),
        ("2026-07-15", "23:59:00", "2026-07-15T22:59:00Z"),
    ];

    #[test]
    fn london_clock_matches_the_table() {
        for &(at, date, clock) in CLOCK {
            assert_eq!(
                london_clock(at.parse().unwrap()),
                (date.parse().unwrap(), clock.parse().unwrap()),
                "{at}"
            );
        }
    }

    #[test]
    fn london_clock_drops_the_seconds() {
        let (date, clock) = london_clock("2026-07-15T12:34:56Z".parse().unwrap());
        assert_eq!(date, "2026-07-15".parse::<NaiveDate>().unwrap());
        assert_eq!(clock, "13:34:00".parse::<NaiveTime>().unwrap());
    }

    #[test]
    fn london_instant_matches_the_table() {
        for &(date, time, expected) in INSTANTS {
            assert_eq!(
                london_instant(date.parse().unwrap(), time.parse().unwrap()),
                expected.parse::<DateTime<Utc>>().unwrap(),
                "{date} {time} London"
            );
        }
    }
}
