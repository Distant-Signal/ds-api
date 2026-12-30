//! A journey's alternatives as served and stored
//! (docs/superpowers/specs/2026-10-22-mid-journey-changes-design.md §5.6,
//! §7, §17): what the planner found from the break point, ranked
//! (`alternative_ranking`), each with the legs a one-tap accept saves.
//!
//! A [`SuggestionSet`] is the response of the alternatives, preview and
//! "I missed this train" routes and the JSON stored on an open break
//! (`journey_breaks.suggestions`), so a deep link renders the stored set at
//! once and an accept saves exactly what was shown.

use std::collections::HashMap;

use chrono::{DateTime, Duration, NaiveDate, Utc};
use serde::{Deserialize, Serialize};
use sqlx::PgPool;

use crate::data::alternative_ranking::{self, Candidate, CandidateTrain, Context, Fit, Pick};
use crate::data::journeys::{ItineraryLeg, UntrackedLeg};
use crate::data::operator_groups;
use crate::data::queries;
use crate::data::transit_planning::{TransitLeg, TransitLegStop, TransitServiceMode};
use crate::data::trip_plan_live;
use crate::data::trip_planning_itinerary::{PlannedItinerary, PlannedLeg};

/// Suggestions older than this are stale (§5.4): 120 seconds, or
/// `JOURNEY_BREAKS_SUGGESTIONS_MAX_AGE_SECS` (chart
/// `api.journeyBreaks.suggestionsMaxAgeSecs`).
pub fn suggestions_max_age() -> Duration {
    static MAX_AGE: std::sync::LazyLock<Duration> = std::sync::LazyLock::new(|| {
        Duration::seconds(trip_plan_live::env_num(
            "JOURNEY_BREAKS_SUGGESTIONS_MAX_AGE_SECS",
            120_i64,
        ))
    });
    *MAX_AGE
}

/// Suggestions whose first train leaves within this of now are stale.
pub const FIRST_TRAIN_DUE_WITHIN: Duration = Duration::minutes(2);

/// At most this many alternatives are kept (§5.6).
pub const MAX_SUGGESTIONS: usize = 9;

/// One leg of an alternative: a train to track, or a Tube ride, bus or
/// walk saved as an untracked leg (as `POST /Journeys/itinerary` takes it).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ts_rs::TS)]
#[serde(
    tag = "kind",
    rename_all = "camelCase",
    rename_all_fields = "camelCase"
)]
#[ts(rename = "ReplanSuggestionLeg")]
pub enum SuggestionLeg {
    Train {
        train_uid: String,
        service_date: NaiveDate,
        origin_crs: Option<String>,
        origin_name: Option<String>,
        destination_crs: Option<String>,
        destination_name: Option<String>,
        /// Live (else timetabled) times at the leg's two calls.
        departure: DateTime<Utc>,
        arrival: DateTime<Utc>,
        /// Timetabled (public) times, for "+N min".
        scheduled_departure: DateTime<Utc>,
        scheduled_arrival: DateTime<Utc>,
        operator: Option<String>,
        operator_name: Option<String>,
        platform: Option<String>,
        cancelled: bool,
        /// Set when the change onto this train works only because it is
        /// running late (additive, DS-141): it could leave earlier. Absent
        /// otherwise, and from a set saved before.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        relies_on_late_departure: Option<trip_plan_live::LateDepartureReliance<DateTime<Utc>>>,
    },
    Untracked {
        #[ts(as = "crate::ts_values::TransitMode")]
        transit_mode: String,
        origin_name: Option<String>,
        destination_name: Option<String>,
        line_name: Option<String>,
        origin_stop_id: Option<String>,
        destination_stop_id: Option<String>,
        planned_departure: DateTime<Utc>,
        planned_arrival: DateTime<Utc>,
        /// The ride's timetable link, as `POST /Journeys/itinerary` takes it
        /// (`transitLineId` without the network in front); left out when the
        /// ride isn't from a transit network's timetable.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        transit_network: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        transit_line_id: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        headsign: Option<String>,
    },
}

/// One ranked alternative.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ts_rs::TS)]
#[serde(rename_all = "camelCase")]
#[ts(rename = "ReplanSuggestion")]
pub struct Suggestion {
    /// Stable within its set (`s1`, `s2`, ...): what an accept names.
    pub id: String,
    pub departure: DateTime<Utc>,
    pub arrival: DateTime<Utc>,
    pub change_count: u32,
    /// Minutes after the booked arrival at the same destination; `None`
    /// when the booked arrival is unknown or the destination differs.
    pub delay_minutes: Option<i64>,
    /// The last current leg this alternative replaces.
    pub through_leg_id: i64,
    // Deprecated (DS-534): `through_leg_id`. This is that leg's opaque id,
    // filled when the set is served ([`SuggestionSet::fill_leg_public_ids`]);
    // empty in a stored set.
    #[serde(default)]
    pub through_leg_public_id: String,
    /// The later booked leg it gets you to in time for, kept (§5.5).
    pub rejoins_leg_id: Option<i64>,
    // `rejoins_leg_id`'s opaque id (DS-534); `null` with it. Filled with
    // `through_leg_public_id`.
    #[serde(default)]
    pub rejoins_leg_public_id: Option<String>,
    pub legs: Vec<SuggestionLeg>,
    pub cost: i64,
    pub fit: Option<Fit>,
    pub fit_label: Option<String>,
    pub fit_reason: Option<String>,
    pub picks: Vec<Pick>,
    pub pick_labels: Vec<String>,
    /// One of the (at most three) cards; the rest are "More options".
    pub card: bool,
    /// The best route on only the journey's preferred operators
    /// (additive, 2026-10-31): their codes. Absent otherwise.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub operator_only: Option<Vec<String>>,
    /// The journey's operator filter left no suggestion, so this one uses
    /// other operators (additive, 2026-10-31). Absent when `false`.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    #[ts(optional = nullable)]
    pub outside_operator_filter: bool,
}

impl Suggestion {
    /// The trains, in order: what identifies an alternative across two
    /// plans (an accept of a stale set finds it again by these).
    pub fn train_key(&self) -> Vec<(String, NaiveDate)> {
        self.legs
            .iter()
            .filter_map(|leg| match leg {
                SuggestionLeg::Train {
                    train_uid,
                    service_date,
                    ..
                } => Some((train_uid.clone(), *service_date)),
                SuggestionLeg::Untracked { .. } => None,
            })
            .collect()
    }

    /// The first train's departure, if any.
    pub fn first_train_departure(&self) -> Option<DateTime<Utc>> {
        self.legs.iter().find_map(|leg| match leg {
            SuggestionLeg::Train { departure, .. } => Some(*departure),
            SuggestionLeg::Untracked { .. } => None,
        })
    }

    /// The legs to save, resolved by `resolve_train` (train UID and date to
    /// the shared `trains` row id).
    pub fn itinerary_legs(
        &self,
        trains_ids: &HashMap<(String, NaiveDate), i64>,
    ) -> Option<Vec<ItineraryLeg>> {
        self.legs
            .iter()
            .map(|leg| match leg {
                SuggestionLeg::Train {
                    train_uid,
                    service_date,
                    origin_crs,
                    destination_crs,
                    scheduled_departure,
                    scheduled_arrival,
                    ..
                } => Some(ItineraryLeg::Train {
                    trains_id: *trains_ids.get(&(train_uid.clone(), *service_date))?,
                    service_date: *service_date,
                    origin_crs: origin_crs.clone(),
                    destination_crs: destination_crs.clone(),
                    booked: crate::data::booked_call::BookedCall::in_order(
                        Some(*scheduled_departure),
                        Some(*scheduled_arrival),
                    ),
                }),
                SuggestionLeg::Untracked {
                    transit_mode,
                    origin_name,
                    destination_name,
                    line_name,
                    origin_stop_id,
                    destination_stop_id,
                    planned_departure,
                    planned_arrival,
                    ..
                } => Some(ItineraryLeg::Untracked(UntrackedLeg {
                    transit_mode: transit_mode.clone(),
                    origin_place: origin_name.clone(),
                    destination_place: destination_name.clone(),
                    line_name: line_name.clone(),
                    planned_departure: *planned_departure,
                    planned_arrival: *planned_arrival,
                    origin_stop_id: origin_stop_id.clone(),
                    destination_stop_id: destination_stop_id.clone(),
                    timetable: None,
                })),
            })
            .collect()
    }
}

/// The train whose leg no longer works, as the sheet and the push name it
/// ("the 10:16 to Charing Cross").
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ts_rs::TS)]
#[serde(rename_all = "camelCase")]
pub struct TriggerTrain {
    // Deprecated (DS-534): use `leg_public_id`.
    pub leg_id: i64,
    // `leg_id`'s opaque id, filled when the set is served
    // ([`SuggestionSet::fill_leg_public_ids`]); empty in a stored set.
    #[serde(default)]
    pub leg_public_id: String,
    /// Its timetabled departure from the leg's boarding station.
    pub departure: Option<DateTime<Utc>>,
    pub origin_name: Option<String>,
    /// The leg's own alighting station.
    pub destination_name: Option<String>,
    /// The train's own destination (what a train is named by).
    pub train_destination_name: Option<String>,
}

/// The alternatives for one break point, as served and stored.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ts_rs::TS)]
#[serde(rename_all = "camelCase")]
pub struct SuggestionSet {
    pub generated_at: DateTime<Utc>,
    /// The break's fingerprint when planned (§5.4); empty with no break.
    pub fingerprint: String,
    /// The first leg replaced.
    pub from_leg_id: i64,
    // `from_leg_id`'s opaque id (DS-534), filled when the set is served
    // ([`SuggestionSet::fill_leg_public_ids`]); empty in a stored set.
    #[serde(default)]
    pub from_leg_public_id: String,
    pub origin_crs: String,
    pub origin_name: Option<String>,
    pub destination_crs: String,
    pub destination_name: Option<String>,
    pub depart_after: DateTime<Utc>,
    /// The booked arrival at the destination (the compensation baseline's).
    pub booked_arrival: Option<DateTime<Utc>>,
    /// The sheet's one-line ticket hint (§17.5).
    pub hint: Option<String>,
    /// The leg's train, when it is a train leg.
    #[serde(default)]
    pub trigger: Option<TriggerTrain>,
    /// Cards first, then the rest by cost.
    pub suggestions: Vec<Suggestion>,
    /// Set by the route on read: stored suggestions that need a re-plan.
    #[serde(default)]
    pub stale: bool,
    /// What the leg's train had done when `GET .../alternatives` planned
    /// these, so the app can word a confirmation for "I missed this train"
    /// (DS-534). Facts only: they never refuse a request. `null` on a
    /// break's stored suggestions.
    #[serde(default)]
    pub leg: Option<AlternativesLegFacts>,
}

/// What the replaced leg's train had done (the facts a "did you really miss
/// it?" check shows; DS data never blocks the traveller's word).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ts_rs::TS)]
#[serde(rename_all = "camelCase")]
pub struct AlternativesLegFacts {
    /// The train has left the leg's boarding station (its live departure
    /// has passed). A leg with no train yet has not.
    pub departed: bool,
    /// The train ran to the leg's alighting station (never true for a
    /// cancelled train).
    pub arrived: bool,
}

impl SuggestionSet {
    /// Fills every leg reference's opaque id (DS-534) from the legs'
    /// `public_id`s. A stored set carries none (a leg's id is as short-lived
    /// as the plan it belongs to), so a set is filled each time it is
    /// served; a leg that no longer exists leaves its reference empty.
    ///
    /// # Errors
    /// The lookup failed.
    pub async fn fill_leg_public_ids(&mut self, pool: &PgPool) -> anyhow::Result<()> {
        let mut ids = vec![self.from_leg_id];
        ids.extend(self.trigger.iter().map(|trigger| trigger.leg_id));
        for suggestion in &self.suggestions {
            ids.push(suggestion.through_leg_id);
            ids.extend(suggestion.rejoins_leg_id);
        }
        ids.sort_unstable();
        ids.dedup();
        let public =
            crate::data::public_id::public_ids::<crate::data::public_id::Leg, _>(pool, &ids)
                .await?;
        self.from_leg_public_id = crate::data::public_id::lookup(&public, self.from_leg_id);
        if let Some(trigger) = &mut self.trigger {
            trigger.leg_public_id = crate::data::public_id::lookup(&public, trigger.leg_id);
        }
        for suggestion in &mut self.suggestions {
            suggestion.through_leg_public_id =
                crate::data::public_id::lookup(&public, suggestion.through_leg_id);
            suggestion.rejoins_leg_public_id =
                crate::data::public_id::lookup_opt(&public, suggestion.rejoins_leg_id);
        }
        Ok(())
    }

    /// Whether these suggestions need re-planning (§5.4): planned for other
    /// inputs, too old, or the first one's first train is about to leave.
    pub fn is_stale(&self, fingerprint: &str, now: DateTime<Utc>) -> bool {
        self.fingerprint != fingerprint
            || now - self.generated_at > suggestions_max_age()
            || self
                .suggestions
                .first()
                .and_then(Suggestion::first_train_departure)
                .is_some_and(|departure| departure - now < FIRST_TRAIN_DUE_WITHIN)
    }

    /// The best (first) alternative's minutes after the booked arrival:
    /// `Some(None)` when nothing was found (severity 4, §6.2).
    pub fn best_delay(&self) -> Option<Option<i64>> {
        match self.suggestions.first() {
            None => Some(None),
            Some(best) => best.delay_minutes.map(Some),
        }
    }
}

/// Where the alternatives are planned to, besides the destination: a later
/// booked leg the traveller could still make (§5.6, the rejoin search).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RejoinTarget {
    pub leg_id: i64,
    /// The last current leg before it (what a rejoin replaces through).
    pub through_leg_id: i64,
    pub boarding_crs: String,
    /// Arrive by this to make the change (its live departure less the
    /// minimum change time).
    pub deadline: DateTime<Utc>,
}

/// One planned itinerary, with what the route knows about it.
#[derive(Debug, Clone)]
pub struct Planned {
    pub itinerary: PlannedItinerary,
    /// The search's service date (the itinerary's minutes are on it).
    pub date: NaiveDate,
    pub through_leg_id: i64,
    pub rejoins_leg_id: Option<i64>,
    /// From the journey's "prefer" operator filter's own search
    /// (2026-10-31): the preferred operators, for the suggestion's
    /// `operatorOnly`.
    pub operator_only: Option<Vec<String>>,
    /// The fallback when the journey's operator filter left nothing
    /// (2026-10-31, spec §5.6): served flagged `outsideOperatorFilter`.
    pub outside_operator_filter: bool,
}

fn instant(date: NaiveDate, minute: u32) -> Option<DateTime<Utc>> {
    trip_plan_live::service_instant(date, minute)
}

/// Whether a planner `TRANSFER` link is known to be a Tube hop: London
/// Underground runs it (`operator` `LT`: the pair also has a `TUBE` link,
/// `planner_operators::attribute_fixed_links`), or both its ends are Tube
/// stops (`tfl_stops::attach_transfer_stops` keeps a cross-station
/// `TRANSFER`'s stops only when both ends have one, through `tfl_stop_crs`).
fn is_tube_hop(operator: Option<&str>, has_both_stops: bool) -> bool {
    operator == Some("LT") || has_both_stops
}

/// The planner's transfer mode as an untracked leg's (the web planner's
/// `transferAsUntracked`): a `TRANSFER` link between two different
/// stations (Euston to Victoria, 19 minutes) is a `tube` leg when it is a
/// known Tube hop (`tube_hop`, [`is_tube_hop`]), else a `transfer` leg.
/// `None` for a `TRANSFER` within one station (the same code at both ends).
fn transfer_mode(
    mode: &str,
    origin_crs: Option<&str>,
    destination_crs: Option<&str>,
    tube_hop: bool,
) -> Option<&'static str> {
    Some(match mode.to_ascii_uppercase().as_str() {
        "WALK" => "walk",
        "TUBE" => "tube",
        "METRO" => "metro",
        "BUS" => "bus",
        "FERRY" => "ferry",
        "TRANSFER" => {
            let code = |crs: Option<&str>| crs.map(|c| c.trim().to_ascii_uppercase());
            if code(origin_crs) == code(destination_crs) {
                return None;
            }
            if tube_hop { "tube" } else { "transfer" }
        }
        _ => return None,
    })
}

/// A planned transfer leg's untracked mode ([`transfer_mode`]); `None` for
/// a train leg or a change within one station.
fn planned_transfer_mode(leg: &PlannedLeg) -> Option<&'static str> {
    let PlannedLeg::Transfer {
        mode,
        origin_crs,
        destination_crs,
        origin_stop,
        destination_stop,
        operator,
        ..
    } = leg
    else {
        return None;
    };
    transfer_mode(
        mode,
        origin_crs.as_deref(),
        destination_crs.as_deref(),
        is_tube_hop(
            operator.as_deref(),
            origin_stop.is_some() && destination_stop.is_some(),
        ),
    )
}

/// The station codes to name `legs` by: each ride's and each walk's ends, as
/// a walk can start or end a plan at a code no train in it calls at.
pub fn station_codes(legs: &[PlannedLeg]) -> impl Iterator<Item = String> + '_ {
    legs.iter().flat_map(|leg| {
        let (PlannedLeg::Train {
            origin_crs,
            destination_crs,
            ..
        }
        | PlannedLeg::Transfer {
            origin_crs,
            destination_crs,
            ..
        }) = leg;
        origin_crs.iter().chain(destination_crs).cloned()
    })
}

/// Station names for every code in `codes` (best effort): the shared
/// [`queries::station_names_for_crs_batch`], so a platform pseudo-CRS
/// (`RDZ`, `ALE`) reads as its station, not a bare code.
pub async fn station_names(pool: &PgPool, codes: &[String]) -> HashMap<String, String> {
    queries::station_names_for_crs_batch(pool, codes)
        .await
        .unwrap_or_else(|err| {
            tracing::warn!(error = ?err, "could not read station names for alternatives");
            HashMap::new()
        })
}

/// Operator names by ATOC code (best effort), through
/// [`operator_groups::operator_display_name`]: the `tocs` name, else DS's
/// own name for the code (`TW`, `QC`, `LF`). A code neither names is absent.
pub async fn operator_names(pool: &PgPool, codes: &[String]) -> HashMap<String, String> {
    if codes.is_empty() {
        return HashMap::new();
    }
    let tocs: HashMap<String, String> = sqlx::query_as::<_, (String, String)>(
        "SELECT atoc_code::text, name FROM tocs WHERE atoc_code::text = ANY($1)",
    )
    .bind(codes)
    .fetch_all(pool)
    .await
    .map_or_else(
        |err| {
            tracing::warn!(error = ?err, "could not read operator names for alternatives");
            HashMap::new()
        },
        |rows| rows.into_iter().collect(),
    );
    codes
        .iter()
        .filter_map(|code| {
            let name =
                operator_groups::operator_display_name(code, tocs.get(code).map(String::as_str))?;
            Some((code.clone(), name))
        })
        .collect()
}

/// A ride on a transit network's timetable as an untracked leg (never a
/// train: its UID is only the timetable's), with its timetable link. A
/// replacement bus is a plain `bus` leg: it has no line, and a bus can't
/// have a `TfL` stop id. `None` when its times can't be placed.
fn ride_leg(
    transit: &TransitLeg,
    date: NaiveDate,
    departure_min: u32,
    arrival_min: u32,
) -> Option<SuggestionLeg> {
    let mode = match transit.service_mode {
        TransitServiceMode::Tram => "tram",
        TransitServiceMode::Tube => "tube",
        TransitServiceMode::Dlr => "dlr",
        TransitServiceMode::ReplacementBus => "bus",
    };
    let line_id = transit.line.as_ref().filter(|_| mode != "bus").map(|line| {
        line.id
            .strip_prefix(&format!("{}:", transit.network))
            .unwrap_or(&line.id)
            .to_owned()
    });
    let stop_id = |stop: &TransitLegStop| (mode != "bus").then(|| stop.id.clone());
    Some(SuggestionLeg::Untracked {
        transit_mode: mode.to_owned(),
        origin_name: Some(transit.origin_stop.name.clone()),
        destination_name: Some(transit.destination_stop.name.clone()),
        line_name: transit.line.as_ref().map(|line| line.name.clone()),
        origin_stop_id: stop_id(&transit.origin_stop),
        destination_stop_id: stop_id(&transit.destination_stop),
        planned_departure: instant(date, departure_min)?,
        planned_arrival: instant(date, arrival_min)?,
        transit_network: line_id.as_ref().map(|_| transit.network.clone()),
        headsign: transit.headsign.clone().filter(|headsign| {
            line_id.is_some()
                && headsign.chars().count() <= crate::data::timetabled_legs::HEADSIGN_MAX_CHARS
        }),
        transit_line_id: line_id,
    })
}

/// The minutes of the transfers in `legs` before its first ride.
fn transfer_minutes<'a>(legs: impl Iterator<Item = &'a PlannedLeg>) -> Duration {
    legs.map_while(|leg| match leg {
        PlannedLeg::Transfer { minutes, .. } => Some(i64::from((*minutes).max(0))),
        PlannedLeg::Train { .. } => None,
    })
    .fold(Duration::zero(), |sum, minutes| {
        sum + Duration::minutes(minutes)
    })
}

/// An itinerary's legs as [`SuggestionLeg`]s, `None` when a ride's times
/// cannot be placed. A transfer starts when the ride before it arrives
/// (else ends when the next leaves) and lasts its minutes; a change within
/// one station is left out, as the web planner saves it. A Tube, DLR or
/// tram ride is an untracked leg ([`ride_leg`]); only in an itinerary with
/// one do transfers in a row follow each other (a walk between two stations
/// of one hub, then one to the train).
#[expect(
    clippy::too_many_lines,
    reason = "one match over the two leg kinds, each mapped field by field"
)]
pub(crate) fn suggestion_legs(
    planned: &Planned,
    names: &HashMap<String, String>,
    operator_names: &HashMap<String, String>,
) -> Option<Vec<SuggestionLeg>> {
    let date = planned.date;
    let legs = &planned.itinerary.legs;
    let has_transit = legs.iter().any(PlannedLeg::is_transit);
    let mut out = Vec::with_capacity(legs.len());
    for (index, leg) in legs.iter().enumerate() {
        match leg {
            PlannedLeg::Train {
                transit: Some(transit),
                departure_min,
                arrival_min,
                ..
            } => out.push(ride_leg(transit, date, *departure_min, *arrival_min)?),
            PlannedLeg::Train {
                train_uid,
                service_date,
                origin_crs,
                destination_crs,
                departure_min,
                arrival_min,
                public_departure,
                public_arrival,
                public_departure_day_offset,
                public_arrival_day_offset,
                scheduled_departure,
                scheduled_arrival,
                departure_day_offset,
                arrival_day_offset,
                operator,
                live,
                ..
            } => {
                let clock = |time: chrono::NaiveTime, offset: u8| {
                    let local = (*service_date + Duration::days(i64::from(offset))).and_time(time);
                    common::zone::london_to_utc_earliest(local)
                };
                let scheduled_dep = match public_departure {
                    Some(time) => clock(*time, public_departure_day_offset.unwrap_or(0)),
                    None => clock(*scheduled_departure, *departure_day_offset),
                }?;
                let scheduled_arr = match public_arrival {
                    Some(time) => clock(*time, public_arrival_day_offset.unwrap_or(0)),
                    None => clock(*scheduled_arrival, *arrival_day_offset),
                }?;
                let leg_live = live.as_ref().and_then(|l| l.as_deref());
                let name = |crs: &Option<String>| {
                    crs.as_ref()
                        .and_then(|code| names.get(code.trim()).cloned())
                };
                out.push(SuggestionLeg::Train {
                    train_uid: train_uid.clone(),
                    service_date: *service_date,
                    origin_crs: origin_crs.clone(),
                    origin_name: name(origin_crs),
                    destination_crs: destination_crs.clone(),
                    destination_name: name(destination_crs),
                    departure: instant(date, *departure_min).unwrap_or(scheduled_dep),
                    arrival: instant(date, *arrival_min).unwrap_or(scheduled_arr),
                    scheduled_departure: scheduled_dep,
                    scheduled_arrival: scheduled_arr,
                    operator: operator.clone(),
                    operator_name: operator
                        .as_ref()
                        .and_then(|code| operator_names.get(code).cloned()),
                    platform: leg_live.and_then(|l| l.platform.clone()),
                    cancelled: leg_live.is_some_and(|l| l.cancelled),
                    relies_on_late_departure: leg_live
                        .and_then(|l| l.relies_on_late_departure.as_ref())
                        .map(|r| trip_plan_live::LateDepartureReliance {
                            scheduled_departure: scheduled_dep,
                            expected_departure: instant(date, *departure_min)
                                .unwrap_or(scheduled_dep),
                            delay_minutes: r.delay_minutes,
                            slack_if_on_time_minutes: r.slack_if_on_time_minutes,
                        }),
                });
            }
            PlannedLeg::Transfer {
                origin_crs,
                destination_crs,
                minutes,
                line,
                origin_stop,
                destination_stop,
                transit_walk,
                ..
            } => {
                let Some(transit_mode) = planned_transfer_mode(leg) else {
                    continue;
                };
                let minutes = Duration::minutes(i64::from((*minutes).max(0)));
                let before = legs[..index].iter().rev().find_map(|l| match l {
                    PlannedLeg::Train { arrival_min, .. } => instant(date, *arrival_min),
                    PlannedLeg::Transfer { .. } => None,
                });
                let after = legs[index + 1..].iter().find_map(|l| match l {
                    PlannedLeg::Train { departure_min, .. } => instant(date, *departure_min),
                    PlannedLeg::Transfer { .. } => None,
                });
                let (earlier, later) = if has_transit {
                    (
                        transfer_minutes(legs[..index].iter().rev()),
                        transfer_minutes(legs[index + 1..].iter()),
                    )
                } else {
                    (Duration::zero(), Duration::zero())
                };
                let Some(start) = before
                    .map(|b| b + earlier)
                    .or_else(|| after.map(|a| a - later - minutes))
                else {
                    continue;
                };
                // Two codes of one station (St Pancras's `SPL` and `STP`)
                // have one name, so each end has its code too, as the
                // website saves such a walk. Not a `tiploc:` one.
                let one_station = match (origin_stop, destination_stop, origin_crs, destination_crs)
                {
                    (None, None, Some(from), Some(to)) => {
                        let (from, to) = (from.trim(), to.trim());
                        let is_crs = |code: &str| {
                            code.len() == 3 && code.bytes().all(|b| b.is_ascii_uppercase())
                        };
                        from != to
                            && is_crs(from)
                            && is_crs(to)
                            && names.contains_key(from)
                            && names.get(from) == names.get(to)
                    }
                    _ => false,
                };
                let place = |stop: &Option<Box<crate::data::tfl_stops::TflStopSummary>>,
                             crs: &Option<String>,
                             towards_stop: bool| {
                    stop.as_ref()
                        .map(|s| s.name.clone())
                        .or_else(|| {
                            crs.as_ref().map(|code| match names.get(code.trim()) {
                                Some(name) if one_station => format!("{name} ({})", code.trim()),
                                Some(name) => name.clone(),
                                None => code.clone(),
                            })
                        })
                        .or_else(|| {
                            // The tram or Tube station end of a walk.
                            transit_walk
                                .as_ref()
                                .filter(|walk| walk.towards_stop == towards_stop)
                                .map(|walk| walk.stop.name.clone())
                        })
                };
                // A walk names its stops but can't have their ids.
                let stop_id = |stop: &Option<Box<crate::data::tfl_stops::TflStopSummary>>| {
                    stop.as_ref()
                        .filter(|_| transit_mode != "walk")
                        .map(|s| s.id.clone())
                };
                out.push(SuggestionLeg::Untracked {
                    transit_mode: transit_mode.to_string(),
                    origin_name: place(origin_stop, origin_crs, false),
                    destination_name: place(destination_stop, destination_crs, true),
                    line_name: line.clone(),
                    origin_stop_id: stop_id(origin_stop),
                    destination_stop_id: stop_id(destination_stop),
                    planned_departure: start,
                    planned_arrival: start + minutes,
                    transit_network: None,
                    transit_line_id: None,
                    headsign: None,
                });
            }
        }
    }
    Some(out)
}

/// Ranking's view of one alternative.
fn candidate(planned: &Planned, legs: &[SuggestionLeg]) -> Option<Candidate> {
    let itinerary = &planned.itinerary;
    let departure = instant(planned.date, itinerary.departure_min)?;
    let arrival = instant(planned.date, itinerary.arrival_min)?;
    let mut tube_or_bus = 0;
    let mut walk_minutes = 0;
    for leg in &itinerary.legs {
        if let PlannedLeg::Transfer { minutes, .. } = leg {
            // A `TRANSFER` between two stations (Euston to Victoria) is
            // most often the Tube, and always more than a change: it counts
            // as a ride, a known Tube hop or not.
            match planned_transfer_mode(leg) {
                Some("tube" | "bus" | "metro" | "transfer") => tube_or_bus += 1,
                Some("walk") => walk_minutes += u32::try_from((*minutes).max(0)).unwrap_or(0),
                _ => {}
            }
        }
    }
    Some(Candidate {
        departure,
        arrival,
        changes: itinerary.change_count,
        tube_or_bus_transfers: tube_or_bus,
        walk_minutes,
        min_slack_minutes: None,
        rejoins: planned.rejoins_leg_id.is_some(),
        relies_on_late_departure: legs.iter().any(|leg| {
            matches!(
                leg,
                SuggestionLeg::Train {
                    relies_on_late_departure: Some(_),
                    ..
                }
            )
        }),
        trains: legs
            .iter()
            .filter_map(|leg| match leg {
                SuggestionLeg::Train {
                    operator,
                    departure,
                    ..
                } => Some(CandidateTrain {
                    operator: operator.clone(),
                    departure: *departure,
                }),
                SuggestionLeg::Untracked { .. } => None,
            })
            .collect(),
    })
}

/// Whether the first train of `legs` leaves before `earliest`: the
/// traveller cannot be there, so the connection rule calls it missed.
fn leaves_before(legs: &[SuggestionLeg], earliest: DateTime<Utc>) -> bool {
    legs.iter()
        .find_map(|leg| match leg {
            SuggestionLeg::Train { departure, .. } => Some(*departure),
            SuggestionLeg::Untracked { .. } => None,
        })
        // Whole minutes, floored (`journey_feasibility::floor_minute`), as
        // the connection rule compares them.
        .is_some_and(|departure| {
            crate::data::journey_feasibility::floor_minute(departure)
                < crate::data::journey_feasibility::floor_minute(earliest)
        })
}

/// Everything [`build_set`] needs besides the plans.
#[derive(Debug, Clone)]
pub struct SetInputs {
    pub fingerprint: String,
    pub from_leg_id: i64,
    pub origin_crs: String,
    pub destination_crs: String,
    pub depart_after: DateTime<Utc>,
    pub booked_arrival: Option<DateTime<Utc>>,
    pub trigger: Option<TriggerTrain>,
    /// The train being replaced (UID, date): never offered as its own
    /// alternative.
    pub exclude_train: Option<(String, NaiveDate)>,
    /// When the traveller can first board (the live ready time plus the
    /// change time): an alternative whose first train leaves earlier is
    /// missed on the connection rule and never offered (DS-638). `None`
    /// when the traveller is not coming from an earlier leg.
    pub earliest_departure: Option<DateTime<Utc>>,
    pub context: Context,
    pub now: DateTime<Utc>,
}

/// Ranks `plans` into a [`SuggestionSet`]: duplicates (the same trains)
/// dropped, options that leave before `depart_after` or are cancelled on
/// live times dropped, at most [`MAX_SUGGESTIONS`] kept, cards first.
#[expect(
    clippy::implicit_hasher,
    clippy::too_many_lines,
    reason = "callers always use the default hasher; one linear pass from plans to the ranked set"
)]
pub fn build_set(
    plans: Vec<Planned>,
    inputs: &SetInputs,
    names: &HashMap<String, String>,
    operator_names: &HashMap<String, String>,
) -> SuggestionSet {
    let mut seen: Vec<Vec<(String, NaiveDate)>> = Vec::new();
    let mut kept: Vec<(Planned, Vec<SuggestionLeg>, Candidate)> = Vec::new();
    for planned in plans {
        if planned.itinerary.live_feasible == Some(false) {
            continue;
        }
        let Some(legs) = suggestion_legs(&planned, names, operator_names) else {
            continue;
        };
        let key: Vec<(String, NaiveDate)> = legs
            .iter()
            .filter_map(|leg| match leg {
                SuggestionLeg::Train {
                    train_uid,
                    service_date,
                    ..
                } => Some((train_uid.clone(), *service_date)),
                SuggestionLeg::Untracked { .. } => None,
            })
            .collect();
        // The same route from the "prefer" search: the kept one is it.
        if planned.operator_only.is_some()
            && let Some(index) = seen.iter().position(|seen| *seen == key)
        {
            kept[index]
                .0
                .operator_only
                .clone_from(&planned.operator_only);
            continue;
        }
        if key.is_empty()
            || seen.contains(&key)
            || inputs
                .exclude_train
                .as_ref()
                .is_some_and(|excluded| key.first() == Some(excluded))
        {
            continue;
        }
        let Some(candidate) = candidate(&planned, &legs) else {
            continue;
        };
        if candidate.departure < inputs.depart_after - Duration::minutes(1) {
            continue;
        }
        if inputs
            .earliest_departure
            .is_some_and(|earliest| leaves_before(&legs, earliest))
        {
            continue;
        }
        seen.push(key);
        kept.push((planned, legs, candidate));
    }
    let candidates: Vec<Candidate> = kept.iter().map(|(_, _, c)| c.clone()).collect();
    let ranking = alternative_ranking::rank(&candidates, &inputs.context);
    let suggestions: Vec<Suggestion> = ranking
        .order
        .into_iter()
        .take(MAX_SUGGESTIONS)
        .enumerate()
        .map(|(position, ranked)| {
            let (planned, legs, candidate) = &kept[ranked.index];
            let ends_at_destination = legs.iter().rev().find_map(|leg| match leg {
                SuggestionLeg::Train {
                    destination_crs, ..
                } => Some(destination_crs.as_deref() == Some(inputs.destination_crs.as_str())),
                SuggestionLeg::Untracked { .. } => None,
            });
            let delay_minutes = inputs
                .booked_arrival
                .filter(|_| ends_at_destination == Some(true) && planned.rejoins_leg_id.is_none())
                .map(|booked| {
                    crate::data::journey_feasibility::whole_minutes(booked, candidate.arrival)
                });
            Suggestion {
                id: format!("s{}", position + 1),
                departure: candidate.departure,
                arrival: candidate.arrival,
                change_count: candidate.changes,
                delay_minutes,
                through_leg_id: planned.through_leg_id,
                through_leg_public_id: String::new(),
                rejoins_leg_id: planned.rejoins_leg_id,
                rejoins_leg_public_id: None,
                legs: legs.clone(),
                cost: ranked.cost,
                fit: ranked.fit,
                fit_label: ranked.fit_label.map(str::to_string),
                fit_reason: ranked.fit_reason,
                pick_labels: ranked.picks.iter().map(|p| p.label().to_string()).collect(),
                picks: ranked.picks,
                card: ranked.card,
                operator_only: planned.operator_only.clone(),
                outside_operator_filter: planned.outside_operator_filter,
            }
        })
        .collect();
    SuggestionSet {
        generated_at: inputs.now,
        fingerprint: inputs.fingerprint.clone(),
        from_leg_id: inputs.from_leg_id,
        from_leg_public_id: String::new(),
        origin_name: names.get(&inputs.origin_crs).cloned(),
        origin_crs: inputs.origin_crs.clone(),
        destination_name: names.get(&inputs.destination_crs).cloned(),
        destination_crs: inputs.destination_crs.clone(),
        depart_after: inputs.depart_after,
        booked_arrival: inputs.booked_arrival,
        hint: ranking.hint.map(str::to_string),
        trigger: inputs.trigger.clone(),
        suggestions,
        stale: false,
        leg: None,
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use chrono::{DateTime, NaiveDate, TimeZone, Utc};

    use super::{
        Planned, SuggestionLeg, candidate, leaves_before, planned_transfer_mode, suggestion_legs,
        transfer_mode,
    };
    use crate::data::tfl_stops::TflStopSummary;
    use crate::data::transit_planning::{TransitLeg, TransitLegStop, TransitServiceMode};
    use crate::data::trip_planning_itinerary::{PlannedItinerary, PlannedLeg};

    #[test]
    fn a_transfer_link_between_stations_is_a_transfer_leg() {
        assert_eq!(
            transfer_mode("TRANSFER", Some("EUS"), Some("VIC"), false),
            Some("transfer")
        );
        assert_eq!(
            transfer_mode("TRANSFER", Some("tiploc:STRATFD"), Some("KGX"), false),
            Some("transfer")
        );
        assert_eq!(
            transfer_mode("TRANSFER", Some("eus"), Some("EUS"), false),
            None
        );
        assert_eq!(transfer_mode("TRANSFER", None, None, false), None);
        assert_eq!(
            transfer_mode("TUBE", Some("EUS"), Some("KGX"), false),
            Some("tube")
        );
    }

    #[test]
    fn a_known_tube_hop_is_a_tube_leg_but_never_a_change_within_a_station() {
        assert_eq!(
            transfer_mode("TRANSFER", Some("EUS"), Some("VIC"), true),
            Some("tube")
        );
        assert_eq!(
            transfer_mode("TRANSFER", Some("EUS"), Some("EUS"), true),
            None
        );
        // Only `TRANSFER` is re-read: a walk stays a walk.
        assert_eq!(
            transfer_mode("WALK", Some("EUS"), Some("VIC"), true),
            Some("walk")
        );
    }

    fn stop(id: &str) -> TflStopSummary {
        TflStopSummary {
            id: id.to_owned(),
            name: id.to_owned(),
            modes: vec!["tube".to_owned()],
            lines: Vec::new(),
        }
    }

    fn transfer(
        mode: &str,
        to: &str,
        operator: Option<&str>,
        stops: bool,
        minutes: i32,
    ) -> PlannedLeg {
        PlannedLeg::Transfer {
            operator: operator.map(str::to_owned),
            estimated_walk: false,
            mode: mode.to_owned(),
            origin_crs: Some("EUS".to_owned()),
            destination_crs: Some(to.to_owned()),
            minutes,
            line: None,
            origin_stop: stops.then(|| Box::new(stop("940GZZLUEUS"))),
            destination_stop: stops.then(|| Box::new(stop("940GZZLUVIC"))),
            access: None,
            transit_walk: None,
            station_walks: None,
        }
    }

    #[test]
    fn a_planned_transfer_is_a_tube_hop_by_its_operator_or_its_two_stops() {
        let mode = |leg: PlannedLeg| planned_transfer_mode(&leg);
        assert_eq!(
            mode(transfer("TRANSFER", "VIC", Some("LT"), false, 19)),
            Some("tube")
        );
        assert_eq!(
            mode(transfer("TRANSFER", "VIC", None, true, 19)),
            Some("tube")
        );
        assert_eq!(
            mode(transfer("TRANSFER", "VIC", None, false, 19)),
            Some("transfer")
        );
        assert_eq!(
            mode(transfer("TRANSFER", "VIC", Some("ds:DLR"), false, 19)),
            Some("transfer")
        );
        assert_eq!(mode(transfer("TRANSFER", "EUS", Some("LT"), true, 5)), None);
    }

    fn planned(legs: Vec<PlannedLeg>) -> Planned {
        Planned {
            itinerary: PlannedItinerary {
                legs,
                change_count: 1,
                access_change_count: 0,
                total_duration_minutes: 60,
                exceeds_recommended_changes: None,
                departure_min: 600,
                arrival_min: 660,
                arrival_tiploc: None,
                departure_tiploc: None,
                live_feasible: None,
                continues_previous_train: false,
                via_satisfied_by: Vec::new(),
                scheduled_only: None,
                alternative: None,
                operator_only: false,
                labels: Vec::new(),
            },
            date: NaiveDate::from_ymd_opt(2026, 11, 2).expect("date"),
            through_leg_id: 1,
            rejoins_leg_id: None,
            operator_only: None,
            outside_operator_filter: false,
        }
    }

    /// The 10:20 to 10:28 ride from Euston to Victoria on `tfl`.
    fn ride(service_mode: TransitServiceMode) -> PlannedLeg {
        let clock = |minute| chrono::NaiveTime::from_hms_opt(10, minute, 0).expect("a time");
        let date = NaiveDate::from_ymd_opt(2026, 11, 2).expect("date");
        let stop = |id: &str, name: &str| TransitLegStop {
            id: id.to_owned(),
            name: name.to_owned(),
            platform: None,
        };
        let is_bus = service_mode == TransitServiceMode::ReplacementBus;
        PlannedLeg::Train {
            train_uid: "tfl:T1".to_owned(),
            service_date: date,
            origin_crs: None,
            destination_crs: None,
            scheduled_departure: clock(20),
            scheduled_arrival: clock(28),
            departure_day_offset: 0,
            arrival_day_offset: 0,
            working_departure: clock(20),
            working_arrival: clock(28),
            working_departure_day_offset: 0,
            working_arrival_day_offset: 0,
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
            departure_min: 620,
            arrival_min: 628,
            live: None,
            transit: Some(Box::new(TransitLeg {
                network: "tfl".to_owned(),
                service_mode,
                live_tracking: false,
                realtime: false,
                service_date: date,
                scheduled_departure: clock(20),
                scheduled_arrival: clock(28),
                departure_day_offset: 0,
                arrival_day_offset: 0,
                line: (!is_bus).then(|| crate::data::transit_planning::TransitLegLine {
                    id: "tfl:victoria".to_owned(),
                    name: "Victoria".to_owned(),
                    colour: None,
                }),
                headsign: Some("Brixton".to_owned()),
                origin_crs: None,
                destination_crs: None,
                origin_stop: stop("940GZZLUEUS", "Euston"),
                destination_stop: stop("940GZZLUVIC", "Victoria"),
                headway_minutes: None,
                notices: Vec::new(),
            })),
        }
    }

    #[test]
    fn a_transit_ride_is_an_untracked_leg_and_walks_in_a_row_follow_on() {
        let json = |legs: Vec<PlannedLeg>| {
            serde_json::to_value(
                suggestion_legs(&planned(legs), &HashMap::new(), &HashMap::new()).expect("legs"),
            )
            .expect("json")
        };
        let legs = json(vec![
            transfer("WALK", "KGX", None, false, 5),
            transfer("WALK", "EUS", None, false, 7),
            ride(TransitServiceMode::Tube),
            transfer("WALK", "VIC", None, false, 3),
            transfer("WALK", "PIM", None, true, 4),
        ]);
        let times: Vec<(&str, &str)> = legs
            .as_array()
            .expect("an array")
            .iter()
            .map(|leg| {
                assert_eq!(leg["kind"], "untracked", "{leg}");
                let clock = |field: &str| leg[field].as_str().expect("a time").get(11..16);
                (
                    clock("plannedDeparture").expect("a clock"),
                    clock("plannedArrival").expect("a clock"),
                )
            })
            .collect();
        assert_eq!(
            times,
            [
                ("10:08", "10:13"),
                ("10:13", "10:20"),
                ("10:20", "10:28"),
                ("10:28", "10:31"),
                ("10:31", "10:35"),
            ]
        );
        let tube = &legs[2];
        assert_eq!(tube["transitMode"], "tube");
        assert_eq!(tube["transitNetwork"], "tfl");
        assert_eq!(tube["transitLineId"], "victoria");
        assert_eq!(tube["lineName"], "Victoria");
        assert_eq!(tube["headsign"], "Brixton");
        assert_eq!(tube["originStopId"], "940GZZLUEUS");
        assert_eq!(tube["destinationName"], "Victoria");
        // A walk names its stops only.
        assert!(legs[4]["originStopId"].is_null(), "{legs}");
        assert!(legs[4].get("transitNetwork").is_none(), "{legs}");

        let bus = &json(vec![ride(TransitServiceMode::ReplacementBus)])[0];
        assert_eq!(bus["transitMode"], "bus");
        assert_eq!(bus["originName"], "Euston");
        assert!(bus["originStopId"].is_null(), "{bus}");
        for field in ["transitNetwork", "transitLineId", "headsign"] {
            assert!(bus.get(field).is_none(), "{bus}");
        }
    }

    /// A walk at the end of a plan is named, not shown by its code.
    #[test]
    fn a_plans_station_codes_include_its_walks() {
        let legs = [
            ride(TransitServiceMode::Tube),
            transfer("WALK", "STP", None, false, 5),
        ];
        assert_eq!(
            super::station_codes(&legs).collect::<Vec<_>>(),
            ["EUS", "STP"]
        );
    }

    /// A walk between two codes of one station (St Pancras's `SPL` and `STP`)
    /// says which each end is; one between two stations has their names, and
    /// a stop has its own.
    #[test]
    fn a_walk_between_two_codes_of_one_station_keeps_them_apart() {
        let names = HashMap::from(
            [
                ("SPL", "London St Pancras International"),
                ("STP", "London St Pancras International"),
                ("EUS", "London Euston"),
                ("tiploc:STPANCI", "London St Pancras International"),
            ]
            .map(|(code, name)| (code.to_owned(), name.to_owned())),
        );
        let ends = |from: &str, to: &str, mode: &str, stops: bool| {
            let mut leg = transfer(mode, to, None, stops, 5);
            if let PlannedLeg::Transfer { origin_crs, .. } = &mut leg {
                *origin_crs = Some(from.to_owned());
            }
            let legs = suggestion_legs(
                &planned(vec![leg, ride(TransitServiceMode::Tube)]),
                &names,
                &HashMap::new(),
            )
            .expect("legs");
            match &legs[0] {
                SuggestionLeg::Untracked {
                    origin_name,
                    destination_name,
                    ..
                } => (
                    origin_name.clone().expect("an origin"),
                    destination_name.clone().expect("a destination"),
                ),
                SuggestionLeg::Train { .. } => panic!("a walk is untracked"),
            }
        };
        let pair = |from: &str, to: &str| (from.to_owned(), to.to_owned());
        let platforms = pair(
            "London St Pancras International (SPL)",
            "London St Pancras International (STP)",
        );
        assert_eq!(ends("SPL", "STP", "WALK", false), platforms);
        assert_eq!(ends("SPL", "STP", "TRANSFER", false), platforms);
        assert_eq!(
            ends("EUS", "STP", "WALK", false),
            pair("London Euston", "London St Pancras International")
        );
        // Only a station code is shown, never a location's own.
        for (from, to) in [("tiploc:STPANCI", "STP"), ("STP", "tiploc:STPANCI")] {
            assert_eq!(
                ends(from, to, "WALK", false),
                pair(
                    "London St Pancras International",
                    "London St Pancras International"
                )
            );
        }
        assert_eq!(ends("XXA", "XXB", "WALK", false), pair("XXA", "XXB"));
        let stop_names = ends("SPL", "STP", "WALK", true);
        assert!(!stop_names.0.ends_with("(SPL)"), "{stop_names:?}");
    }

    /// The ranking's "no Tube" pick and its transfer weight see a
    /// cross-station `TRANSFER` as a ride, as they see a `TUBE` link; a
    /// change within one station, or a walk, is not one.
    #[test]
    fn ranking_counts_a_cross_station_transfer_as_a_tube_or_bus_ride() {
        let count = |legs: Vec<PlannedLeg>| {
            candidate(&planned(legs), &[])
                .expect("candidate")
                .tube_or_bus_transfers
        };
        assert_eq!(
            count(vec![transfer("TUBE", "VIC", Some("LT"), false, 19)]),
            1
        );
        assert_eq!(
            count(vec![transfer("TRANSFER", "VIC", Some("LT"), false, 19)]),
            1
        );
        assert_eq!(count(vec![transfer("TRANSFER", "VIC", None, false, 19)]), 1);
        assert_eq!(count(vec![transfer("TRANSFER", "EUS", None, false, 5)]), 0);
        let walk = candidate(
            &planned(vec![transfer("WALK", "VIC", None, false, 12)]),
            &[],
        )
        .expect("candidate");
        assert_eq!((walk.tube_or_bus_transfers, walk.walk_minutes), (0, 12));
    }

    fn train_leg(departure: DateTime<Utc>) -> SuggestionLeg {
        SuggestionLeg::Train {
            train_uid: "C1".to_owned(),
            service_date: NaiveDate::from_ymd_opt(2026, 11, 2).expect("date"),
            origin_crs: Some("VXH".to_owned()),
            origin_name: None,
            destination_crs: Some("WAT".to_owned()),
            destination_name: None,
            departure,
            arrival: departure + chrono::Duration::minutes(30),
            scheduled_departure: departure,
            scheduled_arrival: departure + chrono::Duration::minutes(30),
            operator: None,
            operator_name: None,
            platform: None,
            cancelled: false,
            relies_on_late_departure: None,
        }
    }

    fn walk() -> SuggestionLeg {
        SuggestionLeg::Untracked {
            transit_mode: "walk".to_owned(),
            origin_name: None,
            destination_name: None,
            line_name: None,
            origin_stop_id: None,
            destination_stop_id: None,
            planned_departure: DateTime::<Utc>::MIN_UTC,
            planned_arrival: DateTime::<Utc>::MIN_UTC,
            transit_network: None,
            transit_line_id: None,
            headsign: None,
        }
    }

    #[test]
    fn a_train_leaving_before_the_traveller_can_board_is_dropped_on_the_minute() {
        let ready = Utc.with_ymd_and_hms(2026, 11, 2, 13, 2, 0).unwrap();
        let at = |minute: u32| Utc.with_ymd_and_hms(2026, 11, 2, 13, minute, 0).unwrap();
        // One minute early is already missed (no one-minute grace).
        assert!(leaves_before(&[train_leg(at(1))], ready));
        assert!(!leaves_before(&[train_leg(at(2))], ready));
        // Only the first train counts, after any walk.
        assert!(leaves_before(&[walk(), train_leg(at(1))], ready));
        assert!(!leaves_before(&[walk()], ready));
    }
}

#[cfg(test)]
mod db_tests {
    #[sqlx::test(migrator = "ds_store::migrate::MIGRATOR")]
    #[ignore = "needs DATABASE_URL (a role that can create databases)"]
    async fn a_platform_pseudo_crs_is_named_like_its_station(pool: sqlx::PgPool) {
        sqlx::query("INSERT INTO stations (crs, name) VALUES ('ZRG', 'Zed Reading')")
            .execute(&pool)
            .await
            .unwrap();
        sqlx::query(
            "INSERT INTO tiploc_crs (tiploc, crs, station_name, stanox, source_sequence) \
             VALUES ('ZRG4AB', 'ZRZ', 'ZED READING (PLATFORMS 4A-4B)', '99902', 1)",
        )
        .execute(&pool)
        .await
        .unwrap();
        let codes = ["ZRG", "ZRZ", "ZRQ"].map(String::from);
        let names = super::station_names(&pool, &codes).await;
        assert_eq!(names["ZRG"], "Zed Reading");
        assert_eq!(names["ZRZ"], "Zed Reading");
        assert!(!names.contains_key("ZRQ"), "{names:?}");
        assert!(super::station_names(&pool, &[]).await.is_empty());
    }

    #[sqlx::test(migrator = "ds_store::migrate::MIGRATOR")]
    #[ignore = "needs DATABASE_URL (a role that can create databases)"]
    async fn operator_names_use_tocs_then_the_display_name_file_then_nothing(pool: sqlx::PgPool) {
        sqlx::query(
            "INSERT INTO tocs (atoc_code, name, legal_name) VALUES \
             ('ZV', 'Zed Vee', 'Zed Vee'), ('QC', 'Tocs CalMac', 'Tocs CalMac')",
        )
        .execute(&pool)
        .await
        .unwrap();
        let codes = ["LF", "TW", "ZV", "QC", "ZU"].map(String::from);
        let names = super::operator_names(&pool, &codes).await;
        assert_eq!(names["LF"], "Lumo");
        assert_eq!(names["TW"], "Tyne and Wear Metro");
        assert_eq!(names["ZV"], "Zed Vee");
        // A `tocs` name is never overridden.
        assert_eq!(names["QC"], "Tocs CalMac");
        assert!(!names.contains_key("ZU"), "{names:?}");
    }
}
