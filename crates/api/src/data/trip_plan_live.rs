//! The `/Trips/plan` live overlay: TRUST and Darwin (LDBWS board) facts
//! applied to a timetable plan, with bounded re-planning. See
//! docs/superpowers/specs/2026-09-28-trips-plan-live-overlay-design.md.
//!
//! Layers, from the bottom:
//!
//! 1. [`TrainLive`]: one train's live profile, built by [`train_live`] from
//!    the same `JourneyStop`s the train page shows
//!    (`journey::build_journey_stops_batch`) plus its TRUST status and
//!    `train_reasons` rows. Pure.
//! 2. [`evaluate_chain`]: that profile applied to the train's timetabled
//!    connections -- which calls still happen, and when. Pure.
//! 3. [`build_overlay`]: every changed train's connections replaced, as a
//!    `trip_planner::ConnectionOverlay`. Pure.
//!    [`LiveSnapshot`] (2026-10-22, `in_search`): the same for every train
//!    of the date TRUST knows to be cancelled or late, from its state alone
//!    ([`snapshot_train_live`]), so the first search already runs on live
//!    times; [`combined_overlay`] lets the per-train reads override it. See
//!    docs/superpowers/specs/2026-10-22-trips-plan-in-search-live-design.md.
//! 4. [`annotate`]: each planned train leg gets its [`LegLive`], its
//!    timetable times restored, and each itinerary its `liveFeasible`. Pure.
//! 5. [`fetch_train_lives_for_plan`]: the batched reads behind (1). The re-planning
//!    loop itself lives in `routes::trips`, which owns the blocking-pool
//!    and permit handling.

use std::collections::{HashMap, HashSet};

use chrono::{DateTime, Duration, NaiveDate, NaiveTime, Utc};
use schedule_query::{Connection, InterchangeData, normalize_tiploc};
use serde::Serialize;
use sqlx::PgPool;
use trip_planner::ConnectionOverlay;

use crate::data::journey::{JourneyStop, JourneyStopsRequest, StopStatus};
use crate::data::trip_plan_darwin::{DarwinFill, StopDarwin};
use crate::data::trip_planning_itinerary::{
    LatestStart, PlannedLeg, SegmentResult, latest_start, transfer_end, waits_for_links,
};

// ---------------------------------------------------------------------------
// Configuration
// ---------------------------------------------------------------------------

/// Tunables, from the environment (chart `api.tripPlanLive.*`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LiveConfig {
    /// Kill-switch, `TRIP_PLAN_LIVE_ENABLED` (default `true`).
    pub enabled: bool,
    /// Re-plans after the first plan for `results=fastest`,
    /// `TRIP_PLAN_LIVE_MAX_REPLANS` (3). CSA is cheap (80-150 ms with live).
    pub max_replans: u32,
    /// Re-plans for `results=options`, `TRIP_PLAN_LIVE_MAX_REPLANS_OPTIONS`
    /// (1). RAPTOR is the expensive pass (0.5-1.3 s with live); one round
    /// caps the worst case near 1 s (repo-owner decision, 2026-09-29).
    pub max_replans_options: u32,
    /// A TRUST delay whose `train_current_state` row was last updated longer
    /// ago than this is ignored, `TRIP_PLAN_LIVE_TRUST_MAX_AGE_MINUTES` (30).
    /// Board freshness is `stop_board::BOARD_FRESHNESS` (10 minutes).
    pub trust_max_age_minutes: i64,
    /// Legs booked to depart more than this far ahead get no live data,
    /// `TRIP_PLAN_LIVE_HORIZON_MINUTES` (180).
    pub horizon_minutes: i64,
    /// ...or more than this long ago, `TRIP_PLAN_LIVE_LOOKBACK_MINUTES` (120).
    pub lookback_minutes: i64,
    /// Most trains read per request, `TRIP_PLAN_LIVE_MAX_TRAINS` (60).
    pub max_trains: usize,
    /// Search on live times from the first search, `TRIP_PLAN_LIVE_IN_SEARCH`
    /// (default `true`): every train of the date that TRUST knows to be
    /// cancelled, cut short, starting late or running late (fresh state) is
    /// replaced in the very first search by the [`LiveSnapshot`], not only
    /// the trains of a plan the re-plan loop has already found. `false` is
    /// the 2026-09-28 behaviour: timetable first, then bounded re-plans.
    pub in_search: bool,
    /// How long one date's [`LiveSnapshot`] is reused before it is read
    /// again, `TRIP_PLAN_LIVE_SNAPSHOT_TTL_SECONDS` (30). TRUST state is
    /// written as movements arrive; 30 s keeps a plan within a minute of the
    /// feed while the read and build run at most twice a minute per date.
    pub snapshot_ttl_seconds: u64,
    /// Fill a train TRUST has no data for from the Darwin Push Port in the
    /// per-train reads, `TRIP_PLAN_LIVE_DARWIN_ENABLED` (default `true`);
    /// see [`crate::data::trip_plan_darwin`]. `false` is TRUST and boards
    /// only.
    pub darwin_fill: bool,
}

impl Default for LiveConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            max_replans: 3,
            max_replans_options: 1,
            trust_max_age_minutes: 30,
            horizon_minutes: 180,
            lookback_minutes: 120,
            max_trains: 60,
            in_search: true,
            snapshot_ttl_seconds: 30,
            darwin_fill: true,
        }
    }
}

/// Trains booked to leave the origin in the hour before `departAfter` whose
/// live data is read up front: a late one may now be catchable.
pub const ORIGIN_LOOKBACK_MINUTES: u32 = 60;
/// At most this many of them.
pub const ORIGIN_LOOKBACK_TRAINS: usize = 20;

impl LiveConfig {
    /// The re-plan budget for a `results` mode: `"departures"` runs several
    /// `"options"` searches a pass, so has its budget.
    pub fn max_replans_for(&self, results: &str) -> u32 {
        if matches!(results, "options" | "departures") {
            self.max_replans_options
        } else {
            self.max_replans
        }
    }

    pub fn from_env() -> Self {
        let default = Self::default();
        Self {
            enabled: env_bool("TRIP_PLAN_LIVE_ENABLED", default.enabled),
            max_replans: env_num("TRIP_PLAN_LIVE_MAX_REPLANS", default.max_replans),
            max_replans_options: env_num(
                "TRIP_PLAN_LIVE_MAX_REPLANS_OPTIONS",
                default.max_replans_options,
            ),
            trust_max_age_minutes: env_num(
                "TRIP_PLAN_LIVE_TRUST_MAX_AGE_MINUTES",
                default.trust_max_age_minutes,
            ),
            horizon_minutes: env_num("TRIP_PLAN_LIVE_HORIZON_MINUTES", default.horizon_minutes),
            lookback_minutes: env_num("TRIP_PLAN_LIVE_LOOKBACK_MINUTES", default.lookback_minutes),
            max_trains: env_num("TRIP_PLAN_LIVE_MAX_TRAINS", default.max_trains),
            in_search: env_bool("TRIP_PLAN_LIVE_IN_SEARCH", default.in_search),
            snapshot_ttl_seconds: env_num(
                "TRIP_PLAN_LIVE_SNAPSHOT_TTL_SECONDS",
                default.snapshot_ttl_seconds,
            ),
            darwin_fill: env_bool("TRIP_PLAN_LIVE_DARWIN_ENABLED", default.darwin_fill),
        }
    }
}

pub(crate) fn env_bool(name: &str, default: bool) -> bool {
    match std::env::var(name) {
        Err(_) => default,
        Ok(raw) => match raw.trim().to_ascii_lowercase().as_str() {
            "true" | "1" | "yes" => true,
            "false" | "0" | "no" => false,
            _ => {
                tracing::warn!(name, raw, default, "invalid boolean; using the default");
                default
            }
        },
    }
}

pub(crate) fn env_num<T: std::str::FromStr + std::fmt::Display + Copy>(
    name: &str,
    default: T,
) -> T {
    match std::env::var(name) {
        Err(_) => default,
        Ok(raw) => raw.trim().parse().unwrap_or_else(|_| {
            tracing::warn!(name, raw, %default, "invalid value; using the default");
            default
        }),
    }
}

// ---------------------------------------------------------------------------
// Time helpers
// ---------------------------------------------------------------------------

/// Minutes from London-local midnight of `date` to `at` (may exceed 1440,
/// like `schedule_query::Connection::departure_min`). `None` before it.
pub fn service_minute(date: NaiveDate, at: DateTime<Utc>) -> Option<u32> {
    let local = common::zone::london_naive(at);
    let minutes = (local - date.and_time(NaiveTime::MIN)).num_minutes();
    u32::try_from(minutes).ok()
}

/// The instant `minute` minutes past London-local midnight of `date`.
pub fn service_instant(date: NaiveDate, minute: u32) -> Option<DateTime<Utc>> {
    let naive = date.and_time(NaiveTime::MIN) + Duration::minutes(i64::from(minute));
    crate::data::eta_blend::london_to_utc(naive)
}

#[expect(
    clippy::cast_possible_truncation,
    clippy::expect_used,
    reason = "minute and day-offset values are bounded by a service day or two; a constant or range-checked time is always valid"
)]
fn minutes_to_clock(total_minutes: u32) -> (NaiveTime, u8) {
    (
        NaiveTime::from_num_seconds_from_midnight_opt((total_minutes % 1440) * 60, 0)
            .expect("minutes modulo 1440 is a valid clock time"),
        (total_minutes / 1440) as u8,
    )
}

#[expect(
    clippy::cast_possible_truncation,
    reason = "clamped to >= 0; delays in minutes are far below i32::MAX"
)]
fn delay_between(scheduled: DateTime<Utc>, observed: DateTime<Utc>) -> i32 {
    (observed - scheduled).num_minutes().max(0) as i32
}

// ---------------------------------------------------------------------------
// 1. One train's live profile
// ---------------------------------------------------------------------------

/// What is known about one call of a train.
#[expect(
    clippy::struct_excessive_bools,
    reason = "independent per-call facts, each read on its own"
)]
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct StopFact {
    /// A passenger can leave from here: `false` when they cannot alight
    /// either, and when the fresh departure board row says the train is
    /// cancelled at this station.
    pub can_board: bool,
    /// The train still reaches this call: `false` when Darwin or TRUST says
    /// it no longer calls here (`StopStatus::Skipped`), or the Push Port has
    /// cancelled the call and TRUST has not reported the train there. A
    /// departure board alone never says so: where a train now ends short, it
    /// shows the departure cancelled and the train still arrives.
    pub can_alight: bool,
    /// Minutes late departing (>= 0): TRUST actual, else a Darwin Push Port
    /// actual, else Darwin's board `etd`, else the TRUST-propagated
    /// estimate, else (no fresh TRUST state) the Push Port's forecast.
    pub dep_delay: Option<i32>,
    /// Minutes late arriving (>= 0): TRUST actual, else a Push Port actual,
    /// else the TRUST estimate, else (no fresh TRUST state) the Push Port's
    /// forecast.
    pub arr_delay: Option<i32>,
    /// `arr_delay` is the train's actual arrival (a TRUST report of the
    /// arrival or a pass, or a Push Port actual), not an estimate.
    pub arr_actual: bool,
    pub departed: bool,
    /// Darwin reports the service as `Delayed` here, with no time.
    pub delayed_unknown: bool,
    /// Live platform, only from a fresh, uniquely matched board row.
    pub platform: Option<String>,
    pub delay_reason: Option<String>,
    pub cancel_reason: Option<String>,
    /// The matched board's poll time.
    pub observed_at: Option<DateTime<Utc>>,
}

/// One train's live profile. See the module doc and [`train_live`].
#[derive(Debug, Clone, Default)]
pub struct TrainLive {
    facts: Vec<StopFact>,
    /// `(normalized TIPLOC, booked minute)` -> index into `facts`, for both
    /// the booked arrival and departure minute of each call.
    index: HashMap<(String, u32), usize>,
    /// Cancelled outright (every call not yet reached).
    whole_cancelled: bool,
    /// Cut short: no call after this booked minute (EN ROUTE / OUT OF PLAN).
    last_served_min: Option<u32>,
    /// Starts late: no call before this booked minute (change of origin).
    first_served_min: Option<u32>,
    /// Latest booked minute at which TRUST reported the train.
    last_reported_min: Option<u32>,
    /// TRUST cancellation reason text (glossary), when cancelled.
    trust_cancel_reason: Option<String>,
    /// When TRUST last updated this train's state.
    trust_observed_at: Option<DateTime<Utc>>,
    /// What the Darwin Push Port filled into this profile.
    darwin_fill: DarwinFill,
}

/// A `train_reasons` row, with its location resolved to a TIPLOC.
#[derive(Debug, Clone, PartialEq, Eq, sqlx::FromRow)]
pub struct ReasonRow {
    pub msg_type: String,
    pub reason_code: String,
    pub canx_type: Option<String>,
    pub tiploc: Option<String>,
}

/// Inputs to [`train_live`].
#[derive(Debug, Clone, Copy)]
pub struct TrainLiveInput<'a> {
    pub date: NaiveDate,
    /// After `build_journey_stops_batch` (movements, skips, boards, TRUST
    /// estimates -- the latter only when the TRUST state was fresh).
    pub stops: &'a [JourneyStop],
    /// `train_current_state.status`; `None` when there is no state row.
    pub status: Option<&'a str>,
    pub state_updated_at: Option<DateTime<Utc>>,
    pub reasons: &'a [ReasonRow],
    /// What the Push Port says of each of `stops`, index for index
    /// ([`crate::data::trip_plan_darwin::resolve`]); empty for none (the
    /// in-search snapshot, journey feasibility, or Darwin off).
    pub darwin: &'a [Option<StopDarwin>],
}

/// Builds a [`TrainLive`]. Rules (design doc §4.2):
/// - a whole-train cancellation is `status = cancelled`, or, with no state
///   row, a `0002` reason row;
/// - an `EN ROUTE`/`OUT OF PLAN` cancellation whose location is one of the
///   train's calls cuts the train after that call instead, unless TRUST
///   reported it at a later call (it ran on);
/// - a `0006` change of origin at one of the calls removes the calls before
///   it, unless TRUST reported the train before it;
/// - Push Port times (`input.darwin`) fill a call's arrival or departure
///   only where TRUST reported neither side of the call, by the rules in
///   [`crate::data::trip_plan_darwin`]: an actual over any estimate, TRUST's
///   carried estimate over a Darwin forecast;
/// - a call the Push Port has cancelled is not served, unless TRUST reported
///   an arrival or departure there. A call it does not know is untouched;
/// - a call whose departure board row is cancelled cannot be boarded at. The
///   train may still arrive there, as its new last stop.
pub fn train_live(input: TrainLiveInput<'_>) -> TrainLive {
    let date = input.date;
    let mut live = TrainLive {
        trust_observed_at: input.state_updated_at,
        ..TrainLive::default()
    };
    // Booked minute of each call (arrival where it has one, else
    // departure), for the ordering rules.
    let mut call_minutes: Vec<(String, Option<u32>, Option<u32>)> = Vec::new();

    for (position, stop) in input.stops.iter().enumerate() {
        let sched_arr = stop
            .timetable
            .working_minute_arrival
            .and_then(|at| service_minute(date, at));
        let sched_dep = stop
            .timetable
            .working_minute_departure
            .and_then(|at| service_minute(date, at));
        let tiploc = stop
            .tiploc
            .as_deref()
            .map(|t| normalize_tiploc(t).to_ascii_uppercase())
            .unwrap_or_default();
        let board = stop.board.as_ref();
        let board_cancelled = board_cancelled(stop);
        let darwin = input.darwin.get(position).copied().flatten();
        let darwin_cancelled = darwin.is_some_and(|d| d.cancelled)
            && stop.actual_arrival.is_none()
            && stop.actual_departure.is_none();
        let calls = stop.stop_status != StopStatus::Skipped && !darwin_cancelled;
        let delays = stop_delays(stop, darwin);
        live.darwin_fill.merge(delays.fill);
        let fact = StopFact {
            can_board: calls && !board_cancelled,
            can_alight: calls,
            dep_delay: delays.departure,
            arr_delay: delays.arrival,
            arr_actual: delays.arrival_actual,
            departed: stop.actual_departure.is_some() || delays.darwin_departed,
            delayed_unknown: board
                .is_some_and(|b| !b.is_cancelled && b.estimated.eq_ignore_ascii_case("Delayed")),
            platform: board.and(stop.platform.clone()),
            delay_reason: board.and_then(|b| b.delay_reason.clone()),
            cancel_reason: board.and_then(|b| b.cancel_reason.clone()),
            observed_at: board.map(|b| b.observed_at),
        };
        let index = live.facts.len();
        live.facts.push(fact);
        for minute in [sched_arr, sched_dep].into_iter().flatten() {
            live.index.entry((tiploc.clone(), minute)).or_insert(index);
        }
        if stop.actual_arrival.is_some() || stop.actual_departure.is_some() {
            let reported = sched_dep.or(sched_arr);
            live.last_reported_min = live.last_reported_min.max(reported);
        }
        call_minutes.push((tiploc, sched_arr, sched_dep));
    }

    apply_reasons(&mut live, &call_minutes, input.status, input.reasons);
    live
}

/// Whether the fresh departure board row shows the train cancelled at `stop`
/// and TRUST has not reported it leaving.
fn board_cancelled(stop: &JourneyStop) -> bool {
    stop.board.as_ref().is_some_and(|b| b.is_cancelled) && stop.actual_departure.is_none()
}

/// One call's delays, from [`stop_delays`].
struct StopDelays {
    arrival: Option<i32>,
    /// The arrival delay is an actual: TRUST's report of the arrival (or a
    /// pass), or a Push Port actual; never an estimate or a forecast.
    arrival_actual: bool,
    departure: Option<i32>,
    /// The departure is a Darwin Push Port actual.
    darwin_departed: bool,
    fill: DarwinFill,
}

/// A call's arrival and departure delays (>= 0), TRUST first and the Push
/// Port's `darwin` times where TRUST has nothing (see
/// [`crate::data::trip_plan_darwin`]).
fn stop_delays(stop: &JourneyStop, darwin: Option<StopDarwin>) -> StopDelays {
    let board = stop.board.as_ref();
    // Every delay here is against the PUBLIC time, the time the
    // connections are planned on (`schedule_query::Connection`), and each
    // pairs like with like:
    // - a reported call: the stop's own `delay_minutes`, which the
    //   journey overlay measured from that TRUST report's own fields
    //   (actual against its gbtt/planned, see `journey`), never TRUST's
    //   actual against a CIF time;
    // - Darwin's board: `etd - std`, both public;
    // - an estimate: the working time plus TRUST's running delay, against
    //   the public time, both CIF-derived;
    // - the Push Port: its actual or forecast against the public time.
    let public_departure = stop.timetable.scheduled_departure();
    let public_arrival = stop.timetable.scheduled_arrival();
    let reported = |side: &str| {
        (stop.last_event_type.as_deref() == Some(side)
            || stop.last_event_type.as_deref() == Some("PASS"))
        .then_some(stop.delay_minutes)
        .flatten()
        .map(|d| d.max(0))
    };
    // Darwin's times count only for a call TRUST has reported neither side
    // of (so they can never lower a reported delay).
    let darwin = darwin
        .filter(|_| stop.actual_arrival.is_none() && stop.actual_departure.is_none())
        .unwrap_or_default();
    let darwin_delay = |at: Option<DateTime<Utc>>, scheduled: Option<DateTime<Utc>>| {
        scheduled.zip(at).map(|(s, a)| delay_between(s, a))
    };
    let mut fill = DarwinFill::default();
    let mut darwin_departed = false;
    let departure = if stop.actual_departure.is_some() {
        reported("DEPARTURE")
    } else if let Some(delay) = darwin_delay(darwin.departure_actual, public_departure) {
        fill.actuals = true;
        darwin_departed = true;
        Some(delay)
    } else {
        let trust = board
            .filter(|b| !b.is_cancelled)
            .and_then(|b| b.delay_minutes)
            .map(|d| d.max(0))
            .or_else(|| {
                public_departure
                    .zip(stop.estimated_departure)
                    .map(|(s, e)| delay_between(s, e))
            });
        trust.or_else(|| {
            let forecast = darwin_delay(darwin.departure_forecast, public_departure);
            fill.forecasts |= forecast.is_some();
            forecast
        })
    };
    let mut arrival_actual = false;
    let arrival = if stop.actual_arrival.is_some() {
        let reported = reported("ARRIVAL");
        arrival_actual = reported.is_some();
        reported
    } else if let Some(delay) = darwin_delay(darwin.arrival_actual, public_arrival) {
        fill.actuals = true;
        arrival_actual = true;
        Some(delay)
    } else {
        public_arrival
            .zip(stop.estimated_arrival)
            .map(|(s, e)| delay_between(s, e))
            .or_else(|| {
                let forecast = darwin_delay(darwin.arrival_forecast, public_arrival);
                fill.forecasts |= forecast.is_some();
                forecast
            })
    };
    StopDelays {
        arrival,
        arrival_actual,
        departure,
        darwin_departed,
        fill,
    }
}

/// The cancellation rules of [`train_live`] (see its doc), shared with the
/// in-search snapshot ([`snapshot_train_live`]) so both read TRUST's
/// cancellations alike. `call_minutes` is each call's normalized TIPLOC and
/// booked working arrival and departure minutes; `live.last_reported_min`
/// must already be set.
fn apply_reasons(
    live: &mut TrainLive,
    call_minutes: &[(String, Option<u32>, Option<u32>)],
    status: Option<&str>,
    reasons: &[ReasonRow],
) {
    let call_at = |tiploc: &str, prefer_departure: bool| -> Option<u32> {
        let wanted = normalize_tiploc(tiploc).to_ascii_uppercase();
        call_minutes
            .iter()
            .find(|(t, _, _)| *t == wanted)
            .and_then(|(_, arr, dep)| {
                if prefer_departure {
                    dep.or(*arr)
                } else {
                    arr.or(*dep)
                }
            })
    };

    let cancellation = reasons.iter().find(|r| r.msg_type == "0002");
    let status_cancelled = status == Some("cancelled");
    match cancellation {
        Some(reason) => {
            let partial = matches!(
                reason.canx_type.as_deref().map(str::trim),
                Some("EN ROUTE" | "OUT OF PLAN")
            );
            let cut = partial
                .then(|| reason.tiploc.as_deref().and_then(|t| call_at(t, false)))
                .flatten();
            match cut {
                Some(cut) => {
                    let ran_on = live.last_reported_min.is_some_and(|r| r > cut);
                    if !ran_on {
                        live.last_served_min = Some(cut);
                    }
                }
                None => {
                    live.whole_cancelled = if status.is_some() {
                        status_cancelled
                    } else {
                        true
                    };
                }
            }
            if live.whole_cancelled || live.last_served_min.is_some() {
                live.trust_cancel_reason =
                    crate::data::train_reasons::reason_text(reason.reason_code.trim())
                        .map(str::to_string);
            }
        }
        None => live.whole_cancelled = status_cancelled,
    }
    if let Some(new_origin) = reasons
        .iter()
        .find(|r| r.msg_type == "0006")
        .and_then(|r| r.tiploc.as_deref())
        .and_then(|t| call_at(t, true))
    {
        let reported_before = live.last_reported_min.is_some_and(|r| r < new_origin);
        if !reported_before {
            live.first_served_min = Some(new_origin);
        }
    }
}

impl TrainLive {
    /// Whether the train has left the call booked at `arrival`/`departure`
    /// (working minutes): TRUST reported its departure, or the Push Port
    /// gave an actual one. An estimate, however far past, is not.
    pub fn departed_from(
        &self,
        tiploc: &str,
        arrival: Option<u32>,
        departure: Option<u32>,
    ) -> bool {
        self.fact(tiploc, [arrival, departure])
            .is_some_and(|fact| fact.departed)
    }

    fn fact(&self, tiploc: &str, minutes: [Option<u32>; 2]) -> Option<&StopFact> {
        let key = normalize_tiploc(tiploc).to_ascii_uppercase();
        minutes
            .into_iter()
            .flatten()
            .find_map(|m| self.index.get(&(key.clone(), m)))
            .map(|&i| &self.facts[i])
    }

    /// Whether a passenger can still board, and alight, at the call booked at
    /// `arrival`/`departure`. The
    /// cut and new-origin minutes are the call's own booked minutes, so a
    /// call is compared by its earlier minute against a cut and by its later
    /// one against a new origin.
    fn served(
        &self,
        arrival: Option<u32>,
        departure: Option<u32>,
        fact: Option<&StopFact>,
    ) -> (bool, bool) {
        let known = fact.map_or((true, true), |f| (f.can_board, f.can_alight));
        let (Some(earliest), Some(latest)) = (arrival.or(departure), departure.or(arrival)) else {
            return known;
        };
        if self.last_reported_min.is_some_and(|r| earliest <= r) {
            // Already reached: history, not a plan.
            return known;
        }
        let withdrawn = self.whole_cancelled
            || self.last_served_min.is_some_and(|cut| earliest > cut)
            || self.first_served_min.is_some_and(|origin| latest < origin);
        if withdrawn { (false, false) } else { known }
    }

    /// Whether anything in this profile is known at all (a delay, a
    /// cancellation or a skip) -- a train with nothing known has no `live`.
    pub fn has_data(&self) -> bool {
        self.whole_cancelled
            || self.last_served_min.is_some()
            || self.first_served_min.is_some()
            || self.last_reported_min.is_some()
            || self.facts.iter().any(|f| {
                !f.can_board
                    || !f.can_alight
                    || f.dep_delay.is_some()
                    || f.arr_delay.is_some()
                    || f.delayed_unknown
            })
    }
}

// ---------------------------------------------------------------------------
// 2. A train's timetabled connections under its profile
// ---------------------------------------------------------------------------

/// One call of a train's connection chain, timetabled and live.
#[expect(
    clippy::struct_excessive_bools,
    reason = "independent per-call facts, each read on its own"
)]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChainPoint {
    /// As in the connections array (possibly padded).
    pub tiploc: String,
    /// Timetabled minutes as planned on: public, else working (see
    /// `schedule_query::Connection::departure_min`).
    pub sched_arr: Option<u32>,
    pub sched_dep: Option<u32>,
    /// The same calls' working-timetable minutes: what TRUST and Darwin
    /// facts are looked up by (design doc P8), and what a leg's calls are
    /// found by in `trip_leg_details`.
    pub work_arr: Option<u32>,
    pub work_dep: Option<u32>,
    pub live_arr: Option<u32>,
    pub live_dep: Option<u32>,
    pub dep_delay: Option<i32>,
    pub arr_delay: Option<i32>,
    /// `arr_delay` is a reported actual for this very call, not a forecast
    /// or a delay carried forward from an earlier one.
    pub arr_actual: bool,
    /// A passenger can still leave from here, and still get here (see
    /// [`StopFact::can_board`] and [`StopFact::can_alight`]).
    pub boards: bool,
    pub alights: bool,
    /// The call's direction flags, carried from the connections (see
    /// `schedule_query::Connection::can_board`/`can_alight`), so a
    /// replacement connection keeps them.
    pub can_board: bool,
    pub can_alight: bool,
}

/// One call while [`evaluate_chain`] reassembles a chain: its TIPLOC, its
/// timetabled arrival and departure minutes, and whether a passenger may
/// board and alight there.
struct ChainCall {
    tiploc: String,
    sched_arr: Option<u32>,
    sched_dep: Option<u32>,
    work_arr: Option<u32>,
    work_dep: Option<u32>,
    can_board: bool,
    can_alight: bool,
}

/// The calls of one train's connections (`chain` sorted by departure, as
/// the day array is), each with its timetabled minutes.
fn chain_calls(chain: &[&Connection]) -> Vec<ChainCall> {
    let mut calls: Vec<ChainCall> = Vec::new();
    for connection in chain {
        match calls.last_mut() {
            Some(last)
                if normalize_tiploc(&last.tiploc) == normalize_tiploc(&connection.from_tiploc)
                    && last.sched_dep.is_none() =>
            {
                last.sched_dep = Some(connection.departure_min);
                last.work_dep = Some(connection.working_departure_min);
                last.can_board = connection.can_board;
            }
            _ => calls.push(ChainCall {
                tiploc: connection.from_tiploc.to_string(),
                sched_arr: None,
                sched_dep: Some(connection.departure_min),
                work_arr: None,
                work_dep: Some(connection.working_departure_min),
                can_board: connection.can_board,
                can_alight: true,
            }),
        }
        calls.push(ChainCall {
            tiploc: connection.to_tiploc.to_string(),
            sched_arr: Some(connection.arrival_min),
            sched_dep: None,
            work_arr: Some(connection.working_arrival_min),
            work_dep: None,
            can_board: true,
            can_alight: connection.can_alight,
        });
    }
    calls
}

/// The calls of one train's connections (`chain` sorted by departure, as the
/// day array is), with [`TrainLive`] applied: which are still served, and
/// their live times. Delays propagate forward from the last call with a
/// known delay, never backward; a call before any known delay keeps its
/// timetable time. Live times are made monotone along the train.
#[expect(
    clippy::cast_sign_loss,
    reason = "the value is clamped to >= 0 first, and minute values fit easily"
)]
pub fn evaluate_chain(chain: &[&Connection], live: &TrainLive) -> Vec<ChainPoint> {
    let calls = chain_calls(chain);
    let mut carry: Option<i32> = None;
    let mut floor = 0u32;
    calls
        .into_iter()
        .map(|call| {
            let ChainCall {
                tiploc,
                sched_arr,
                sched_dep,
                work_arr,
                work_dep,
                can_board,
                can_alight,
            } = call;
            let fact = live.fact(&tiploc, [work_arr, work_dep]);
            let known_arr = fact.and_then(|f| f.arr_delay);
            let arr_actual = known_arr.is_some() && fact.is_some_and(|f| f.arr_actual);
            let arr_delay = known_arr.or(carry);
            if known_arr.is_some() {
                carry = known_arr;
            }
            let known_dep = fact.and_then(|f| f.dep_delay);
            let dep_delay = known_dep.or(carry);
            if known_dep.is_some() {
                carry = known_dep;
            }
            let live_arr = sched_arr.map(|a| {
                let t = (a + arr_delay.unwrap_or(0).max(0) as u32).max(floor);
                floor = t;
                t
            });
            let live_dep = sched_dep.map(|d| {
                let t = (d + dep_delay.unwrap_or(0).max(0) as u32).max(floor);
                floor = t;
                t
            });
            let (boards, alights) = live.served(work_arr, work_dep, fact);
            ChainPoint {
                boards,
                alights,
                tiploc,
                sched_arr,
                sched_dep,
                work_arr,
                work_dep,
                live_arr,
                live_dep,
                dep_delay: sched_dep.and(dep_delay),
                arr_delay: sched_arr.and(arr_delay),
                arr_actual: sched_arr.is_some() && arr_actual,
                can_board,
                can_alight,
            }
        })
        .collect()
}

/// The connections `points` leave in the graph: one between each pair of
/// consecutive calls the train still makes, at live times; one it reaches
/// but nobody can leave from (or the reverse) keeps its connections, not
/// boardable (or alightable) there. `None` when that is exactly the timetable
/// (nothing to replace).
pub fn adjusted_connections(uid: &str, points: &[ChainPoint]) -> Option<Vec<Connection>> {
    let unchanged = points
        .iter()
        .all(|p| p.boards && p.alights && p.live_arr == p.sched_arr && p.live_dep == p.sched_dep);
    if unchanged {
        return None;
    }
    let served: Vec<&ChainPoint> = points.iter().filter(|p| p.boards || p.alights).collect();
    Some(
        served
            .windows(2)
            .filter_map(|pair| {
                let (from, to) = (pair[0], pair[1]);
                Some(Connection {
                    operator: schedule_query::OperatorId::UNKNOWN,
                    uid: uid.to_string().into(),
                    from_tiploc: from.tiploc.clone().into(),
                    to_tiploc: to.tiploc.clone().into(),
                    departure_min: from.live_dep?,
                    arrival_min: to.live_arr?,
                    working_departure_min: from.work_dep?,
                    working_arrival_min: to.work_arr?,
                    can_board: from.can_board && from.boards,
                    can_alight: to.can_alight && to.alights,
                })
            })
            .collect(),
    )
}

// ---------------------------------------------------------------------------
// 3. The overlay
// ---------------------------------------------------------------------------

/// Every train's timetabled connections, for the UIDs in `uids`, in day
/// order -- one pass over the day array.
#[expect(
    clippy::implicit_hasher,
    reason = "callers always use the default hasher"
)]
pub fn chains_for(
    connections: &[Connection],
    uids: &HashSet<String>,
) -> HashMap<String, Vec<Connection>> {
    let mut chains: HashMap<String, Vec<Connection>> = HashMap::new();
    if uids.is_empty() {
        return chains;
    }
    for connection in connections {
        if uids.contains(connection.uid.as_str()) {
            chains
                .entry(connection.uid.to_string())
                .or_default()
                .push(connection.clone());
        }
    }
    chains
}

/// The overlay for every train in `lives` whose profile changes its
/// connections, and how many timetabled connections it withdraws.
#[expect(
    clippy::implicit_hasher,
    reason = "callers always use the default hasher"
)]
pub fn build_overlay(
    chains: &HashMap<String, Vec<Connection>>,
    lives: &HashMap<String, TrainLive>,
) -> (ConnectionOverlay, usize) {
    let mut replaced: Vec<String> = Vec::new();
    let mut replacements: Vec<Connection> = Vec::new();
    let mut withdrawn = 0;
    for (uid, live) in lives {
        let Some(chain) = chains.get(uid) else {
            continue;
        };
        let refs: Vec<&Connection> = chain.iter().collect();
        if let Some(adjusted) = adjusted_connections(uid, &evaluate_chain(&refs, live)) {
            replaced.push(uid.clone());
            withdrawn += chain.len();
            // A replacement is the same train: it keeps the operator an
            // operator filter matches on (operator filtering spec §5.5).
            let operator = chain
                .first()
                .map_or(schedule_query::OperatorId::UNKNOWN, |c| c.operator);
            replacements.extend(adjusted.into_iter().map(|mut connection| {
                connection.operator = operator;
                connection
            }));
        }
    }
    (ConnectionOverlay::new(replaced, replacements), withdrawn)
}

// ---------------------------------------------------------------------------
// 3b. The in-search snapshot
// ---------------------------------------------------------------------------

/// One train's TRUST state as the in-search snapshot reads it: the
/// `train_current_state` row (if any) and the `train_reasons` rows.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SnapshotState {
    pub status: Option<String>,
    /// TRUST's running delay against the working timetable, minutes.
    pub delay_minutes: Option<i32>,
    pub updated_at: Option<DateTime<Utc>>,
    /// The actual time of the movement TRUST last reported.
    pub event_time: Option<DateTime<Utc>>,
    pub reasons: Vec<ReasonRow>,
}

/// A train's live profile from its TRUST state alone -- what the in-search
/// snapshot knows of every running train without the per-train reads
/// (movements, boards) of [`fetch_train_lives`]. The same rules:
///
/// - the delay is TRUST's actual minus the working time; each call ahead
///   of the last report gets `working + delay`, as a delay against its
///   public time (the time the connections are planned on), never below
///   it: early running is ignored, and a public time padded later than the
///   working one absorbs that much of the delay;
/// - it carries forward undiminished to the end of the train (no recovery
///   is assumed: DS has no model for it, and the train page shows the same
///   flat estimate), and only to calls after the one last reported
///   (`event_time` less the delay is that call's booked working minute);
///   calls already reached keep their timetable times;
/// - a delay from a state older than `trust_max_age_minutes` is ignored;
///   cancellations, cuts and changes of origin are facts and never go
///   stale ([`apply_reasons`]).
pub fn snapshot_train_live(
    date: NaiveDate,
    chain: &[&Connection],
    state: &SnapshotState,
    config: &LiveConfig,
    now: DateTime<Utc>,
) -> TrainLive {
    let status = state.status.as_deref();
    let fresh = state
        .updated_at
        .is_some_and(|at| now - at <= Duration::minutes(config.trust_max_age_minutes));
    let delay = state
        .delay_minutes
        .filter(|delay| *delay > 0 && fresh && status == Some("en_route"));
    let reported_min = match (status, state.event_time) {
        (Some("en_route" | "completed"), Some(at)) => service_minute(date, at).and_then(|m| {
            u32::try_from(i64::from(m) - i64::from(state.delay_minutes.unwrap_or(0))).ok()
        }),
        _ => None,
    };
    let mut live = TrainLive {
        trust_observed_at: state.updated_at,
        last_reported_min: reported_min,
        ..TrainLive::default()
    };
    let calls = chain_calls(chain);
    let mut call_minutes: Vec<(String, Option<u32>, Option<u32>)> = Vec::with_capacity(calls.len());
    for call in &calls {
        let tiploc = normalize_tiploc(&call.tiploc).to_ascii_uppercase();
        let ahead = call
            .work_arr
            .or(call.work_dep)
            .is_some_and(|minute| reported_min.is_none_or(|reported| minute > reported));
        if let Some(delay) = delay.filter(|_| ahead) {
            let shift = |public: Option<u32>, working: Option<u32>| {
                public.zip(working).map(|(public, working)| {
                    let late = i64::from(working) + i64::from(delay) - i64::from(public);
                    i32::try_from(late.max(0)).unwrap_or(i32::MAX)
                })
            };
            let index = live.facts.len();
            live.facts.push(StopFact {
                can_board: true,
                can_alight: true,
                dep_delay: shift(call.sched_dep, call.work_dep),
                arr_delay: shift(call.sched_arr, call.work_arr),
                ..StopFact::default()
            });
            for minute in [call.work_arr, call.work_dep].into_iter().flatten() {
                live.index.entry((tiploc.clone(), minute)).or_insert(index);
            }
        }
        call_minutes.push((tiploc, call.work_arr, call.work_dep));
    }
    apply_reasons(&mut live, &call_minutes, status, &state.reasons);
    live
}

/// Every train of one service date that TRUST knows to be cancelled, cut
/// short, starting late or (fresh state) running late, as replacement
/// connections the searches walk from the very first plan
/// ([`LiveConfig::in_search`]). Built once per date and shared by every
/// request for `snapshot_ttl_seconds`; the cached day graph is never
/// touched (the overlay is a [`ConnectionOverlay`], as for the re-plans).
/// Only trains whose connections it changes are kept.
#[derive(Debug, Default)]
pub struct LiveSnapshot {
    pub overlay: std::sync::Arc<ConnectionOverlay>,
    pub lives: HashMap<String, TrainLive>,
    /// The timetabled connections of every train in `lives`.
    pub chains: HashMap<String, Vec<Connection>>,
}

impl LiveSnapshot {
    /// Builds the snapshot of `states` (by train UID) on `date`'s day array.
    /// One pass over `connections`.
    pub fn build(
        connections: &[Connection],
        date: NaiveDate,
        states: &HashMap<String, SnapshotState>,
        config: &LiveConfig,
        now: DateTime<Utc>,
    ) -> Self {
        let uids: HashSet<String> = states.keys().cloned().collect();
        let mut chains = chains_for(connections, &uids);
        let mut lives: HashMap<String, TrainLive> = HashMap::new();
        for (uid, state) in states {
            let Some(chain) = chains.get(uid) else {
                continue;
            };
            let refs: Vec<&Connection> = chain.iter().collect();
            lives.insert(
                uid.clone(),
                snapshot_train_live(date, &refs, state, config, now),
            );
        }
        let (overlay, _) = build_overlay(&chains, &lives);
        lives.retain(|uid, _| overlay.replaced_uids().contains(uid));
        chains.retain(|uid, _| overlay.replaced_uids().contains(uid));
        Self {
            overlay: std::sync::Arc::new(overlay.indexed(connections)),
            lives,
            chains,
        }
    }

    /// How many trains the snapshot changes.
    pub fn trains(&self) -> usize {
        self.lives.len()
    }
}

/// The overlay a search runs on: every train read one by one
/// ([`fetch_train_lives`]: movements, boards, skips) as `lives` says, and
/// every other train the `snapshot` changes as it says. A train read one
/// by one whose profile changes nothing is the timetable again, even if
/// the snapshot had it late. Also returns how many timetabled connections
/// it withdraws.
#[expect(
    clippy::implicit_hasher,
    reason = "callers always use the default hasher"
)]
pub fn combined_overlay(
    snapshot: Option<&LiveSnapshot>,
    chains: &HashMap<String, Vec<Connection>>,
    lives: &HashMap<String, TrainLive>,
) -> (ConnectionOverlay, usize) {
    let (precise, withdrawn) = build_overlay(chains, lives);
    let Some(snapshot) = snapshot.filter(|snapshot| !snapshot.overlay.is_empty()) else {
        return (precise, withdrawn);
    };
    let kept = |uid: &str| !lives.contains_key(uid);
    let mut replaced: Vec<String> = precise.replaced_uids().iter().cloned().collect();
    replaced.extend(
        snapshot
            .overlay
            .replaced_uids()
            .iter()
            .filter(|uid| kept(uid))
            .cloned(),
    );
    let mut replacements = precise.replacements().to_vec();
    replacements.extend(
        snapshot
            .overlay
            .replacements()
            .iter()
            .filter(|connection| kept(&connection.uid))
            .cloned(),
    );
    let snapshot_withdrawn: usize = snapshot
        .chains
        .iter()
        .filter(|(uid, _)| kept(uid))
        .map(|(_, chain)| chain.len())
        .sum();
    (
        ConnectionOverlay::new(replaced, replacements),
        withdrawn + snapshot_withdrawn,
    )
}

#[derive(Debug, sqlx::FromRow)]
struct SnapshotStateRow {
    trains_id: i64,
    train_uid: String,
    status: Option<String>,
    delay_minutes: Option<i32>,
    updated_at: Option<DateTime<Utc>>,
    event_time: Option<DateTime<Utc>>,
}

/// Reads the TRUST state of every train on `date` the snapshot may change:
/// cancelled, carrying a cancellation or change-of-origin reason, or en
/// route late with a state updated within `trust_max_age_minutes`. Two
/// queries, on the `trains (service_date)` index. Never writes.
pub async fn fetch_snapshot_states(
    pool: &PgPool,
    date: NaiveDate,
    config: &LiveConfig,
    now: DateTime<Utc>,
) -> anyhow::Result<HashMap<String, SnapshotState>> {
    let rows: Vec<SnapshotStateRow> = sqlx::query_as(
        "SELECT tr.id AS trains_id, tr.train_uid, cs.status, cs.delay_minutes, \
                cs.updated_at, cs.event_time \
         FROM trains tr \
         LEFT JOIN train_current_state cs ON cs.trains_id = tr.id \
         WHERE tr.service_date = $1 \
           AND (cs.status = 'cancelled' \
                OR (cs.status = 'en_route' AND cs.delay_minutes > 0 AND cs.updated_at >= $2) \
                OR EXISTS (SELECT 1 FROM train_reasons r WHERE r.trains_id = tr.id))",
    )
    .bind(date)
    .bind(now - Duration::minutes(config.trust_max_age_minutes))
    .fetch_all(pool)
    .await?;
    if rows.is_empty() {
        return Ok(HashMap::new());
    }
    let ids: Vec<i64> = rows.iter().map(|row| row.trains_id).collect();
    let reason_rows: Vec<ReasonDbRow> = sqlx::query_as(
        "SELECT r.trains_id, r.msg_type, r.reason_code, r.canx_type, s.tiploc \
         FROM train_reasons r \
         LEFT JOIN stanox_crs s ON s.stanox = r.loc_stanox \
         WHERE r.trains_id = ANY($1)",
    )
    .bind(&ids)
    .fetch_all(pool)
    .await?;
    let mut reasons: HashMap<i64, Vec<ReasonRow>> = HashMap::new();
    for row in reason_rows {
        reasons.entry(row.trains_id).or_default().push(row.reason);
    }
    Ok(rows
        .into_iter()
        .map(|row| {
            let state = SnapshotState {
                status: row.status,
                delay_minutes: row.delay_minutes,
                updated_at: row.updated_at,
                event_time: row.event_time,
                reasons: reasons.remove(&row.trains_id).unwrap_or_default(),
            };
            (row.train_uid, state)
        })
        .collect())
}

// ---------------------------------------------------------------------------
// 4. Annotation
// ---------------------------------------------------------------------------

/// A train leg's live status, served as the leg's `live`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, ts_rs::TS)]
#[serde(rename_all = "camelCase")]
pub struct LegLive {
    /// `Cancelled`, `Departed`, `Late`, `Delayed`, `OnTime` or `Scheduled`
    /// -- the `stop_live_status` vocabulary, for the boarding call.
    #[ts(as = "crate::ts_values::LegLiveStatus")]
    pub status: &'static str,
    /// The train does not call at the boarding or alighting stop today.
    pub cancelled: bool,
    /// Minutes late departing the boarding stop, when known or propagated.
    pub delay_minutes: Option<i32>,
    /// Minutes late arriving at the alighting stop, when known or propagated.
    pub arrival_delay_minutes: Option<i32>,
    /// The alighting stop's arrival is an actual: the train has reached
    /// (or passed) it and `arrivalDelayMinutes` is how late it was. Absent
    /// when the arrival is an estimate, a forecast or a delay carried from
    /// an earlier call (additive, DS-534).
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    #[ts(optional = nullable)]
    pub arrival_is_actual: bool,
    /// Darwin's cancel/delay text, else TRUST's cancellation reason.
    pub reason: Option<String>,
    /// `darwin` or `trust`, when `reason` is set.
    pub reason_source: Option<&'static str>,
    /// Live platform at the boarding stop (fresh board only).
    pub platform: Option<String>,
    /// When the newest fact behind this was observed.
    pub observed_at: Option<DateTime<Utc>>,
    /// Whether the change onto this leg from the previous train leg still
    /// works on live times; `None` for the first train leg.
    pub interchange_feasible: Option<bool>,
    /// Set when that change works only because this train is running late
    /// (additive, DS-141; absent otherwise): see [`LateDepartureReliance`].
    #[serde(skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub relies_on_late_departure: Option<LateDepartureReliance<NaiveTime>>,
}

/// Everything [`annotate`] needs.
pub struct LiveContext<'a> {
    pub date: NaiveDate,
    pub now: DateTime<Utc>,
    pub config: &'a LiveConfig,
    pub interchange: &'a InterchangeData,
    /// The trains read one by one ([`fetch_train_lives`]), and their
    /// timetabled connections.
    pub chains: &'a HashMap<String, Vec<Connection>>,
    pub lives: &'a HashMap<String, TrainLive>,
    /// The in-search snapshot, when the searches ran on one: what is known
    /// of every other train.
    pub snapshot: Option<&'a LiveSnapshot>,
    /// UIDs the searches saw replaced (their leg minutes are live times).
    pub overlaid: &'a HashSet<String>,
    /// Which of `overlaid` the searches saw as read one by one (`lives`);
    /// the rest as the snapshot had them.
    pub overlaid_read: &'a HashSet<String>,
    /// The traveller's extra minutes to change trains the searches ran
    /// with (DS-798; 0 for none): added to every change judged here, never
    /// to staying aboard one train.
    pub change_extra_minutes: u32,
}

impl LiveContext<'_> {
    fn chain(&self, uid: &str) -> Option<&Vec<Connection>> {
        self.chains
            .get(uid)
            .or_else(|| self.snapshot?.chains.get(uid))
    }

    /// The best known profile: read one by one, else the snapshot's.
    fn best_profile(&self, uid: &str) -> Option<&TrainLive> {
        self.lives
            .get(uid)
            .or_else(|| self.snapshot?.lives.get(uid))
    }

    /// The profile the searches ran on for `uid`, when they saw it replaced.
    fn searched_profile(&self, uid: &str) -> Option<&TrainLive> {
        if !self.overlaid.contains(uid) {
            return None;
        }
        if self.overlaid_read.contains(uid) {
            self.lives.get(uid)
        } else {
            self.snapshot?.lives.get(uid)
        }
    }
}

/// Whether a leg booked to depart at `minute` is inside the live window.
pub fn within_horizon(
    date: NaiveDate,
    minute: u32,
    now: DateTime<Utc>,
    config: &LiveConfig,
) -> bool {
    service_instant(date, minute).is_some_and(|at| {
        at >= now - Duration::minutes(config.lookback_minutes)
            && at <= now + Duration::minutes(config.horizon_minutes)
    })
}

/// Train UIDs of `segments`' legs inside the live window.
pub fn uids_in_window(
    segments: &[SegmentResult],
    date: NaiveDate,
    now: DateTime<Utc>,
    config: &LiveConfig,
) -> Vec<String> {
    let mut uids: Vec<String> = segments
        .iter()
        .flat_map(|s| &s.itineraries)
        .flat_map(|i| &i.legs)
        .filter_map(|leg| match leg {
            PlannedLeg::Train {
                train_uid,
                departure_min,
                ..
            } if within_horizon(date, *departure_min, now, config)
                // A transit trip (DS-164) has no live data to read.
                && !crate::data::transit_planning::is_transit_uid(train_uid) =>
            {
                Some(train_uid.clone())
            }
            _ => None,
        })
        .collect();
    uids.sort();
    uids.dedup();
    uids
}

/// UIDs booked to leave any of `origin_tiplocs` in the hour before
/// `depart_after_min` (at most [`ORIGIN_LOOKBACK_TRAINS`], latest first).
pub fn origin_lookback_uids(
    connections: &[Connection],
    origin_tiplocs: &[String],
    depart_after_min: u32,
) -> Vec<String> {
    let from = depart_after_min.saturating_sub(ORIGIN_LOOKBACK_MINUTES);
    let start = connections.partition_point(|c| c.departure_min < from);
    let end = connections.partition_point(|c| c.departure_min < depart_after_min);
    let origins: HashSet<&str> = origin_tiplocs.iter().map(|t| normalize_tiploc(t)).collect();
    let mut uids: Vec<String> = Vec::new();
    for connection in connections[start..end].iter().rev() {
        if origins.contains(normalize_tiploc(&connection.from_tiploc))
            && !uids.iter().any(|uid| uid == connection.uid.as_str())
        {
            uids.push(connection.uid.to_string());
            if uids.len() == ORIGIN_LOOKBACK_TRAINS {
                break;
            }
        }
    }
    uids
}

/// Whether an [`annotate`]d plan no longer works on live times: an
/// itinerary with a cancelled leg, an impossible change or an end outside
/// the time asked, or a journey whose change at a waypoint no longer works on live times (for a chained
/// plan: an onward segment searched from before the previous segment's live
/// arrival plus change time). Staying aboard through a waypoint is always
/// fine. This is what triggers a
/// re-plan; a plan that is merely late is annotated, not re-planned.
///
/// `extra`: the traveller's extra change minutes the plan was searched with
/// (DS-798), on every waypoint change.
pub fn plan_invalidated(
    segments: &[SegmentResult],
    interchange: &InterchangeData,
    extra: u32,
) -> bool {
    if segments
        .iter()
        .flat_map(|s| &s.itineraries)
        .any(|i| i.live_feasible == Some(false))
    {
        return true;
    }
    segments.windows(2).any(|pair| {
        let (previous, next) = (&pair[0].itineraries, &pair[1].itineraries);
        if previous.len() == next.len() {
            // A joint plan's aligned journeys (`plan_trip`): each journey's
            // own change at the waypoint.
            return previous.iter().zip(next).any(|(previous, next)| {
                next.departure_min
                    < crate::data::trip_planning_itinerary::waypoint_ready_min(
                        previous,
                        next,
                        interchange,
                        extra,
                    )
            });
        }
        let ready =
            crate::data::trip_planning_itinerary::chain_ready_min(previous, interchange, extra);
        let earliest_onward = next.iter().map(|i| i.departure_min).min();
        matches!((ready, earliest_onward), (Some(ready), Some(onward)) if onward < ready)
    })
}

/// Whether any of `seeds` (trains booked to leave the origin before
/// `depart_after_min`) now leaves one of `origin_tiplocs` at or after it on
/// live times -- a late train that has become catchable, worth a re-plan.
#[expect(
    clippy::implicit_hasher,
    reason = "callers always use the default hasher"
)]
pub fn seed_became_catchable(
    seeds: &[String],
    chains: &HashMap<String, Vec<Connection>>,
    lives: &HashMap<String, TrainLive>,
    origin_tiplocs: &[String],
    depart_after_min: u32,
) -> bool {
    let origins: HashSet<&str> = origin_tiplocs.iter().map(|t| normalize_tiploc(t)).collect();
    seeds.iter().any(|uid| {
        let (Some(chain), Some(live)) = (chains.get(uid), lives.get(uid)) else {
            return false;
        };
        let refs: Vec<&Connection> = chain.iter().collect();
        evaluate_chain(&refs, live).iter().any(|p| {
            p.boards
                && origins.contains(normalize_tiploc(&p.tiploc))
                && p.sched_dep.is_some_and(|d| d < depart_after_min)
                && p.live_dep.is_some_and(|d| d >= depart_after_min)
        })
    })
}

/// The one rule for whether a change works: the next train leaves at or
/// after the traveller is ready (`ready_min`, the live arrival plus any
/// walk) plus the change time. Shared by [`annotate`] and saved journeys
/// (`journey_feasibility`), so the planner and a journey page never
/// disagree. CIF publishes a minimum change time as the shortest change
/// that IS timetabled to work, so equal is enough.
pub fn interchange_feasible(departure_min: i64, ready_min: i64, change_minutes: u32) -> bool {
    departure_min >= ready_min + i64::from(change_minutes)
}

/// A change that works only because the train it changes onto is running
/// late (DS-141): served as a train leg's `live.reliesOnLateDeparture` on
/// `/Trips/plan` (`T` a local clock time), and as a saved journey's
/// `connection.reliesOnLateDeparture` and an alternative's train leg's
/// (`T` an instant). Absent otherwise.
///
/// The live overlay keeps a late train late (no recovery is modelled), so
/// such a change is offered, but the train could make up time and leave
/// nearer its booked time, before the traveller can reach it.
#[derive(
    Debug, Clone, PartialEq, Eq, Serialize, serde::Deserialize, ts_rs::TS, schemars::JsonSchema,
)]
#[serde(rename_all = "camelCase")]
pub struct LateDepartureReliance<T> {
    /// The onward train's timetabled (public, else working) departure.
    pub scheduled_departure: T,
    /// Its expected (live) departure, which the change was judged on.
    pub expected_departure: T,
    /// `expected_departure` less `scheduled_departure`, in minutes.
    pub delay_minutes: i64,
    /// The spare minutes the change would have, after its minimum change
    /// time, were the train to leave on time: always negative (that many
    /// minutes short).
    pub slack_if_on_time_minutes: i64,
}

/// The one rule for [`LateDepartureReliance`], shared by [`annotate`] and
/// saved journeys (`journey_feasibility`): the change works on the onward
/// train's expected departure (`live_dep_min`) but not on its timetabled
/// one (`sched_dep_min`), both by [`interchange_feasible`] from the same
/// `ready_min` (the traveller's live arrival plus any walk). Returns the
/// slack the change would have on time (negative), else `None`.
///
/// Only the strong case is flagged. A change that also works on the
/// timetable is not, however little slack the timetable leaves: if the
/// train recovers to its booked time the traveller still makes it, so
/// "it could leave earlier" is no risk to them. A change that fails on
/// live times is not flagged either; it is already infeasible.
pub fn late_departure_slack(
    sched_dep_min: i64,
    live_dep_min: i64,
    ready_min: i64,
    change_minutes: u32,
) -> Option<i64> {
    (interchange_feasible(live_dep_min, ready_min, change_minutes)
        && !interchange_feasible(sched_dep_min, ready_min, change_minutes))
    .then(|| sched_dep_min - ready_min - i64::from(change_minutes))
}

fn change_minutes(interchange: &InterchangeData, tiploc: &str) -> u32 {
    match schedule_query::minimum_change_time(interchange, tiploc) {
        schedule_query::ChangeTime::Finite(minutes) => minutes,
        schedule_query::ChangeTime::NoInterchange => 0,
    }
}

/// Fills every train leg's `live` (inside the window, or on a train the
/// search had live times for: `Some(None)` when nothing is known, `Some(Some(..))` otherwise), restores its timetable
/// times where the search saw live ones, sets `interchangeFeasible` and each
/// itinerary's `liveFeasible` -- `false` for a cancelled leg, an impossible
/// change, (arrive-by) a live arrival after the segment's `arriveBy`, or
/// (depart-after) a first train the traveller cannot make, as it leaves
/// before the time asked.
#[expect(
    clippy::cast_sign_loss,
    clippy::too_many_lines,
    reason = "the value is clamped to >= 0 first, and minute values fit easily; long but linear; splitting it would scatter its shared state across helpers"
)]
pub fn annotate(segments: &mut [SegmentResult], ctx: &LiveContext<'_>) {
    let waits = waits_for_links(segments);
    let after = |leg: &PlannedLeg, arrival: u32| match leg {
        PlannedLeg::Transfer { .. } if waits => {
            transfer_end(leg, arrival, ctx.interchange, ctx.date)
        }
        PlannedLeg::Transfer { minutes, .. } => arrival + (*minutes).max(0) as u32,
        PlannedLeg::Train { .. } => arrival,
    };
    for segment in segments.iter_mut() {
        for itinerary in &mut segment.itineraries {
            let mut feasible = true;
            // Live arrival of the previous train leg, plus transfer minutes
            // walked since.
            let mut previous_arrival: Option<u32> = None;
            let mut previous_uid: Option<String> = None;
            for leg in &mut itinerary.legs {
                match leg {
                    PlannedLeg::Transfer { .. } => {
                        previous_arrival = previous_arrival.map(|arrival| after(leg, arrival));
                    }
                    PlannedLeg::Train {
                        train_uid,
                        from_tiploc,
                        to_tiploc,
                        departure_min,
                        arrival_min,
                        working_departure,
                        working_arrival,
                        working_departure_day_offset,
                        working_arrival_day_offset,
                        live,
                        ..
                    } => {
                        let uid = train_uid.as_str();
                        let searched = ctx.searched_profile(uid);
                        let in_overlay = searched.is_some();
                        let matched = ctx.best_profile(uid).zip(ctx.chain(uid)).and_then(
                            |(train_live, chain)| {
                                let refs: Vec<&Connection> = chain.iter().collect();
                                let same = |p: &ChainPoint, tiploc: &str| {
                                    normalize_tiploc(&p.tiploc) == normalize_tiploc(tiploc)
                                };
                                // The leg's calls by their timetabled minutes:
                                // its own, or, when the search ran on live
                                // times, those of the calls it ran on.
                                let (board_sched, alight_sched) = match searched {
                                    Some(searched) => {
                                        let points = evaluate_chain(&refs, searched);
                                        let board = points.iter().find(|p| {
                                            same(p, from_tiploc)
                                                && p.live_dep == Some(*departure_min)
                                        })?;
                                        let alight = points.iter().find(|p| {
                                            same(p, to_tiploc) && p.live_arr == Some(*arrival_min)
                                        })?;
                                        (board.sched_dep?, alight.sched_arr?)
                                    }
                                    None => (*departure_min, *arrival_min),
                                };
                                let points = evaluate_chain(&refs, train_live);
                                let board = points.iter().find(|p| {
                                    same(p, from_tiploc) && p.sched_dep == Some(board_sched)
                                })?;
                                let alight = points.iter().find(|p| {
                                    same(p, to_tiploc) && p.sched_arr == Some(alight_sched)
                                })?;
                                Some((train_live, board.clone(), alight.clone()))
                            },
                        );

                        // The leg's own timetable and live minutes.
                        let (sched_dep, live_dep, live_arr) = match &matched {
                            Some((_, board, alight)) => (
                                board.sched_dep.unwrap_or(*departure_min),
                                board.live_dep.unwrap_or(*departure_min),
                                alight.live_arr.unwrap_or(*arrival_min),
                            ),
                            None => (*departure_min, *departure_min, *arrival_min),
                        };
                        // The leg's working times from the timetable, not the
                        // live minutes an overlaid search ran on:
                        // `trip_leg_details::attach_leg_details`, which runs
                        // after this, finds the leg's calls by them and sets
                        // `scheduled*` (public, else working).
                        if in_overlay
                            && let Some((_, board, alight)) = &matched
                            && let (Some(work_dep), Some(work_arr)) =
                                (board.work_dep, alight.work_arr)
                        {
                            (*working_departure, *working_departure_day_offset) =
                                minutes_to_clock(work_dep);
                            (*working_arrival, *working_arrival_day_offset) =
                                minutes_to_clock(work_arr);
                        }
                        *departure_min = live_dep;
                        *arrival_min = live_arr;

                        // A change needs the traveller's extra on top
                        // (DS-798), as the searches charged it; staying
                        // aboard needs none.
                        let change = change_minutes(ctx.interchange, from_tiploc)
                            + if previous_uid.as_deref() == Some(uid) {
                                0
                            } else {
                                ctx.change_extra_minutes
                            };
                        let interchange_feasible = previous_arrival.map(|arrival| {
                            interchange_feasible(i64::from(live_dep), i64::from(arrival), change)
                        });
                        // Judged on the same live times as
                        // `interchange_feasible`, so the two never disagree;
                        // never for staying aboard one train.
                        let relies_on_late_departure = previous_arrival
                            .filter(|_| previous_uid.as_deref() != Some(uid))
                            .and_then(|arrival| {
                                let slack = late_departure_slack(
                                    i64::from(sched_dep),
                                    i64::from(live_dep),
                                    i64::from(arrival),
                                    change,
                                )?;
                                Some(LateDepartureReliance {
                                    scheduled_departure: minutes_to_clock(sched_dep).0,
                                    expected_departure: minutes_to_clock(live_dep).0,
                                    delay_minutes: i64::from(live_dep) - i64::from(sched_dep),
                                    slack_if_on_time_minutes: slack,
                                })
                            });
                        previous_arrival = Some(live_arr);
                        previous_uid = Some(uid.to_string());

                        // Outside the window a leg shows no live data, unless
                        // the search ran on this train's: the journey's times
                        // are the late ones, so the leg must say why.
                        if !within_horizon(ctx.date, sched_dep, ctx.now, ctx.config) && !in_overlay
                        {
                            *live = Some(None);
                            continue;
                        }
                        let leg_live = matched.and_then(|(train_live, board, alight)| {
                            if !train_live.has_data() {
                                return None;
                            }
                            let fact = train_live.fact(&board.tiploc, [board.work_dep, None]);
                            let cancelled = !board.boards || !alight.alights;
                            let (reason, reason_source) = if cancelled {
                                match fact.and_then(|f| f.cancel_reason.clone()) {
                                    Some(text) => (Some(text), Some("darwin")),
                                    None => match train_live.trust_cancel_reason.clone() {
                                        Some(text) => (Some(text), Some("trust")),
                                        None => (None, None),
                                    },
                                }
                            } else {
                                match fact.and_then(|f| f.delay_reason.clone()) {
                                    Some(text) => (Some(text), Some("darwin")),
                                    None => (None, None),
                                }
                            };
                            let status = if cancelled {
                                "Cancelled"
                            } else if fact.is_some_and(|f| f.departed) {
                                "Departed"
                            } else if fact.is_some_and(|f| f.delayed_unknown) {
                                "Delayed"
                            } else {
                                match board.dep_delay {
                                    Some(d) if d >= 1 => "Late",
                                    Some(_) => "OnTime",
                                    None => "Scheduled",
                                }
                            };
                            Some(LegLive {
                                status,
                                cancelled,
                                delay_minutes: board.dep_delay,
                                arrival_delay_minutes: alight.arr_delay,
                                arrival_is_actual: alight.arr_actual,
                                reason,
                                reason_source,
                                platform: fact.and_then(|f| f.platform.clone()),
                                observed_at: fact
                                    .and_then(|f| f.observed_at)
                                    .max(train_live.trust_observed_at),
                                interchange_feasible,
                                relies_on_late_departure,
                            })
                        });
                        if leg_live.as_ref().is_some_and(|l| l.cancelled)
                            || interchange_feasible == Some(false)
                        {
                            feasible = false;
                        }
                        *live = Some(leg_live.map(Box::new));
                    }
                }
            }
            // Live start and end: a leading train's live departure (a
            // leading walk starts when it started), and the last train's
            // live arrival plus any walk after it. Unchanged when the
            // itinerary has no train leg.
            let mut last_arrival = None;
            for leg in &itinerary.legs {
                match leg {
                    PlannedLeg::Transfer { .. } => {
                        last_arrival = last_arrival.map(|arrival| after(leg, arrival));
                    }
                    PlannedLeg::Train { arrival_min, .. } => last_arrival = Some(*arrival_min),
                }
            }
            if let Some(PlannedLeg::Train { departure_min, .. }) = itinerary.legs.first() {
                itinerary.departure_min = *departure_min;
            }
            if let Some(arrival) = last_arrival {
                itinerary.arrival_min = arrival.max(itinerary.departure_min);
                itinerary.total_duration_minutes = itinerary.arrival_min - itinerary.departure_min;
            }
            // Arrive-by: a live arrival after the segment's deadline misses
            // it (for an earlier waypoint segment, the deadline is the latest
            // arrival that still makes an onward itinerary).
            if segment
                .arrive_by_min
                .is_some_and(|deadline| itinerary.arrival_min > deadline)
            {
                feasible = false;
            }
            itinerary.live_feasible = Some(feasible);
        }
    }
    // Depart-after, the mirror of the deadline above: the first train leaves
    // before the traveller can be there. The search had it later than it is:
    // the snapshot carries TRUST's last delay, and the train read by itself
    // has a better time from the board or an actual one. Without a re-plan it
    // would be found again from every time between the two, so "later" would
    // never get past it. Either way of searching: no start makes it. A later
    // waypoint segment's change is `plan_invalidated`'s.
    let from = segments
        .first()
        .and_then(|first| first.depart_after_min)
        .unwrap_or(0);
    let journeys = segments.first().map_or(0, |first| first.itineraries.len());
    for journey in 0..journeys {
        let missed = match latest_start(
            segments,
            journey,
            ctx.interchange,
            ctx.date,
            ctx.change_extra_minutes,
        ) {
            LatestStart::Anytime => false,
            LatestStart::By(starts) => starts.first().is_some_and(|start| *start < from),
            LatestStart::Never => true,
        };
        if missed {
            segments[0].itineraries[journey].live_feasible = Some(false);
        }
    }
}

// ---------------------------------------------------------------------------
// 5. Reads
// ---------------------------------------------------------------------------

#[derive(Debug, sqlx::FromRow)]
struct TrainRow {
    trains_id: i64,
    train_uid: String,
    skipped_stations: Vec<String>,
    platform: Option<String>,
    planned_platform: Option<String>,
    status: Option<String>,
    delay_minutes: Option<i32>,
    updated_at: Option<DateTime<Utc>>,
}

#[derive(Debug, sqlx::FromRow)]
struct CallingPointRow {
    uid: String,
    tiploc: String,
    kind: String,
    booked_arrival: Option<NaiveTime>,
    booked_departure: Option<NaiveTime>,
    day_offset: i16,
    platform: Option<String>,
}

#[derive(Debug, sqlx::FromRow)]
struct ReasonDbRow {
    trains_id: i64,
    #[sqlx(flatten)]
    reason: ReasonRow,
}

/// The `trains.calling_points` JSON shape (`schedule_matching`'s
/// `ScheduleCallingPointDto`) for rows of `schedule_calling_points_full`,
/// so `build_journey_stops_batch` gets every train's calling points from
/// this one batched read instead of one fallback query per train (feed
/// created `trains` rows carry no `calling_points`).
fn calling_points_json(rows: &[&CallingPointRow]) -> serde_json::Value {
    serde_json::Value::Array(
        rows.iter()
            .filter_map(|row| {
                let kind = match row.kind.as_str() {
                    "origin" => schedule_query::CallingPointKind::Origin,
                    "intermediate" => schedule_query::CallingPointKind::Intermediate,
                    "terminate" => schedule_query::CallingPointKind::Terminate,
                    _ => return None,
                };
                Some(serde_json::json!({
                    "tiploc": row.tiploc,
                    "kind": kind,
                    "bookedArrival": row.booked_arrival,
                    "bookedDeparture": row.booked_departure,
                    "dayOffset": u8::try_from(row.day_offset).unwrap_or(0),
                    "platform": row.platform,
                }))
            })
            .collect(),
    )
}

/// The `trains` and `train_current_state` rows of `uids` on `date`.
async fn read_train_rows(
    pool: &PgPool,
    date: NaiveDate,
    uids: &[String],
) -> anyhow::Result<Vec<TrainRow>> {
    Ok(sqlx::query_as(
        "SELECT tr.id AS trains_id, tr.train_uid, tr.skipped_stations, tr.platform, \
                tr.planned_platform, cs.status, cs.delay_minutes, cs.updated_at \
         FROM trains tr \
         LEFT JOIN train_current_state cs ON cs.trains_id = tr.id \
         WHERE tr.service_date = $1 AND tr.train_uid = ANY($2)",
    )
    .bind(date)
    .bind(uids)
    .fetch_all(pool)
    .await?)
}

/// Each train's calling points as `trains.calling_points` JSON.
fn calling_points_by_uid(rows: &[CallingPointRow]) -> HashMap<&str, serde_json::Value> {
    let mut by_uid: HashMap<&str, Vec<&CallingPointRow>> = HashMap::new();
    for row in rows {
        by_uid.entry(row.uid.as_str()).or_default().push(row);
    }
    by_uid
        .iter()
        .map(|(uid, rows)| (*uid, calling_points_json(rows)))
        .collect()
}

/// Adds a placeholder row for every train of `uids` with no `trains` row
/// (TRUST has never heard of it), returning their UIDs: with Darwin on they
/// still get a profile (no TRUST state, no reasons), kept only if Darwin
/// knew something. No `trains` id is 0, so a placeholder reads no events.
fn add_trains_without_rows(trains: &mut Vec<TrainRow>, uids: &[String]) -> HashSet<String> {
    let have: HashSet<String> = trains.iter().map(|t| t.train_uid.clone()).collect();
    let mut added = HashSet::new();
    for uid in uids {
        if have.contains(uid) || !added.insert(uid.clone()) {
            continue;
        }
        trains.push(TrainRow {
            trains_id: 0,
            train_uid: uid.clone(),
            skipped_stations: Vec::new(),
            platform: None,
            planned_platform: None,
            status: None,
            delay_minutes: None,
            updated_at: None,
        });
    }
    added
}

/// One read of the Push Port's locations for every train that has stops and
/// that `darwin` reads.
/// Best effort: a failed read is logged and gives `None`, which is not "no
/// record" (see [`darwin_stops`]).
async fn darwin_calls_for(
    pool: &PgPool,
    date: NaiveDate,
    trains: &[TrainRow],
    built: &[anyhow::Result<Option<Vec<JourneyStop>>>],
    darwin: DarwinUse,
) -> Option<HashMap<String, crate::data::trip_plan_darwin::TrainCalls>> {
    let with_stops: Vec<&str> = trains
        .iter()
        .zip(built)
        .filter(|(_, stops)| matches!(stops, Ok(Some(stops)) if darwin.reads(stops)))
        .map(|(train, _)| train.train_uid.as_str())
        .collect();
    match crate::data::trip_plan_darwin::fetch_calls(pool, date, &with_stops).await {
        Ok(calls) => Some(calls),
        Err(err) => {
            tracing::warn!(error = ?err, "trip plan live: Darwin read failed; using TRUST and boards only");
            None
        }
    }
}

/// What the Push Port says of each of train `uid`'s `stops`, as `darwin` uses
/// it, from [`darwin_calls_for`]'s `calls`. Where that read failed there is
/// nothing to say whether the train still arrives where a departure board
/// shows it cancelled, so the board counts for alighting too: otherwise one
/// failed read would end a real break as recovered, and the next would open
/// it again.
fn darwin_stops(
    darwin: DarwinUse,
    uid: &str,
    stops: &[JourneyStop],
    calls: Option<&HashMap<String, crate::data::trip_plan_darwin::TrainCalls>>,
) -> Vec<Option<StopDarwin>> {
    let Some(calls) = calls else {
        return stops
            .iter()
            .map(|stop| {
                board_cancelled(stop).then(|| StopDarwin {
                    cancelled: true,
                    ..StopDarwin::default()
                })
            })
            .collect();
    };
    calls
        .get(uid)
        .map(|calls| darwin.resolve(stops, calls))
        .unwrap_or_default()
}

/// How [`read_train_lives`] uses the Darwin Push Port.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DarwinUse {
    Off,
    /// Only whether it agrees with a departure board that shows a call
    /// cancelled: whether the train still arrives there.
    BoardCancellations,
    /// Its times, and as [`Self::BoardCancellations`].
    Times,
    /// Its times, and the calls it has cancelled.
    TimesAndCancellations,
}

impl DarwinUse {
    /// [`crate::data::trip_plan_darwin::resolve`], less what this use leaves
    /// out.
    fn resolve(
        self,
        stops: &[JourneyStop],
        calls: &crate::data::trip_plan_darwin::TrainCalls,
    ) -> Vec<Option<StopDarwin>> {
        let mut resolved = crate::data::trip_plan_darwin::resolve(stops, calls);
        if self == Self::TimesAndCancellations {
            return resolved;
        }
        for (stop, found) in stops.iter().zip(&mut resolved) {
            let Some(found) = found else { continue };
            let cancelled = found.cancelled && board_cancelled(stop);
            *found = StopDarwin {
                cancelled,
                ..if self == Self::Times {
                    *found
                } else {
                    StopDarwin::default()
                }
            };
        }
        resolved
    }

    /// Whether a train with these stops is read from the Push Port.
    fn reads(self, stops: &[JourneyStop]) -> bool {
        match self {
            Self::Off => false,
            Self::BoardCancellations => stops.iter().any(board_cancelled),
            Self::Times | Self::TimesAndCancellations => true,
        }
    }
}

/// Reads the live profile of every train in `uids` on `date`: one query for
/// the `trains`/`train_current_state` rows, one for their calling points,
/// one for `train_reasons`, then `build_journey_stops_batch`. A train with
/// no `trains` row is absent. TRUST and boards only, except that the Push
/// Port is asked whether a train still arrives where a departure board shows
/// it cancelled (unless `config.darwin_fill` is off): journey feasibility
/// reads trains this way. Never writes.
pub async fn fetch_train_lives(
    pool: &PgPool,
    date: NaiveDate,
    uids: &[String],
    config: &LiveConfig,
    now: DateTime<Utc>,
) -> anyhow::Result<HashMap<String, TrainLive>> {
    let darwin = if config.darwin_fill {
        DarwinUse::BoardCancellations
    } else {
        DarwinUse::Off
    };
    read_train_lives(pool, date, uids, config, now, darwin).await
}

/// [`fetch_train_lives`] with the Darwin Push Port's times: where TRUST has
/// no data for a train (no state, or a stale one) or for a call, they fill
/// in, by the rules in [`crate::data::trip_plan_darwin`]; one more query for
/// the whole list. With `config.darwin_fill` off, exactly
/// [`fetch_train_lives`]. A train with no `trains` row is kept when Darwin
/// gave it something. For journey feasibility: a call only Darwin has cancelled gives no times and
/// nothing else, as a profile that no longer serves it would open a journey
/// break.
pub async fn fetch_train_lives_with_darwin(
    pool: &PgPool,
    date: NaiveDate,
    uids: &[String],
    config: &LiveConfig,
    now: DateTime<Utc>,
) -> anyhow::Result<HashMap<String, TrainLive>> {
    let darwin = if config.darwin_fill {
        DarwinUse::Times
    } else {
        DarwinUse::Off
    };
    read_train_lives(pool, date, uids, config, now, darwin).await
}

/// [`fetch_train_lives_with_darwin`] for the plan being annotated or
/// re-planned (`/Trips/plan`, and the searches made for a journey): a call
/// the Push Port has cancelled is also no longer served, so a leg that boards
/// or alights there is cancelled and the search avoids it (DS-1004).
pub async fn fetch_train_lives_for_plan(
    pool: &PgPool,
    date: NaiveDate,
    uids: &[String],
    config: &LiveConfig,
    now: DateTime<Utc>,
) -> anyhow::Result<HashMap<String, TrainLive>> {
    let darwin = if config.darwin_fill {
        DarwinUse::TimesAndCancellations
    } else {
        DarwinUse::Off
    };
    read_train_lives(pool, date, uids, config, now, darwin).await
}

async fn read_train_lives(
    pool: &PgPool,
    date: NaiveDate,
    uids: &[String],
    config: &LiveConfig,
    now: DateTime<Utc>,
    darwin: DarwinUse,
) -> anyhow::Result<HashMap<String, TrainLive>> {
    if uids.is_empty() {
        return Ok(HashMap::new());
    }
    let mut trains = read_train_rows(pool, date, uids).await?;
    let without_row = match darwin {
        DarwinUse::Off | DarwinUse::BoardCancellations => HashSet::new(),
        DarwinUse::Times | DarwinUse::TimesAndCancellations => {
            add_trains_without_rows(&mut trains, uids)
        }
    };
    if trains.is_empty() {
        return Ok(HashMap::new());
    }
    let found: Vec<&str> = trains.iter().map(|t| t.train_uid.as_str()).collect();
    let calling_points: Vec<CallingPointRow> = sqlx::query_as(
        "SELECT uid, tiploc, kind, booked_arrival, booked_departure, day_offset, platform \
         FROM schedule_calling_points_full \
         WHERE service_date = $1 AND uid = ANY($2) ORDER BY uid, seq",
    )
    .bind(date)
    .bind(&found)
    .fetch_all(pool)
    .await?;
    let trains_ids: Vec<i64> = trains
        .iter()
        .map(|t| t.trains_id)
        .filter(|id| *id != 0)
        .collect();
    let reason_rows: Vec<ReasonDbRow> = sqlx::query_as(
        "SELECT r.trains_id, r.msg_type, r.reason_code, r.canx_type, s.tiploc \
         FROM train_reasons r \
         LEFT JOIN stanox_crs s ON s.stanox = r.loc_stanox \
         WHERE r.trains_id = ANY($1)",
    )
    .bind(&trains_ids)
    .fetch_all(pool)
    .await?;

    let json_by_uid = calling_points_by_uid(&calling_points);
    let mut reasons: HashMap<i64, Vec<ReasonRow>> = HashMap::new();
    for row in reason_rows {
        reasons.entry(row.trains_id).or_default().push(row.reason);
    }

    let max_age = Duration::minutes(config.trust_max_age_minutes);
    let requests: Vec<JourneyStopsRequest<'_>> = trains
        .iter()
        .map(|train| JourneyStopsRequest {
            trains_id: train.trains_id,
            train_uid: &train.train_uid,
            service_date: date,
            calling_points_json: json_by_uid.get(train.train_uid.as_str()),
            // Stale TRUST state: no propagated estimate (actual times
            // still apply -- they are facts).
            current_delay_minutes: train
                .delay_minutes
                .filter(|_| train.updated_at.is_some_and(|at| now - at <= max_age)),
            skipped_stations: &train.skipped_stations,
            platform: train.platform.as_deref(),
            planned_platform: train.planned_platform.as_deref(),
            // Trip-plan legs show no pre-departure prediction (DS-127 is
            // the tracked-train views).
            predicted_late_minutes: None,
        })
        .collect();
    let built = crate::data::journey::build_journey_stops_batch(pool, &requests).await?;
    let darwin_calls = darwin_calls_for(pool, date, &trains, &built, darwin).await;

    let mut out = HashMap::new();
    for (train, stops) in trains.iter().zip(built) {
        let stops = match stops {
            Ok(Some(stops)) => stops,
            Ok(None) => continue,
            Err(err) => {
                tracing::warn!(error = ?err, uid = %train.train_uid, "trip plan live: stops failed for one train");
                continue;
            }
        };
        let darwin_stops = darwin_stops(darwin, &train.train_uid, &stops, darwin_calls.as_ref());
        let profile = train_live(TrainLiveInput {
            date,
            stops: &stops,
            status: train.status.as_deref(),
            state_updated_at: train.updated_at,
            reasons: reasons
                .get(&train.trains_id)
                .map(Vec::as_slice)
                .unwrap_or_default(),
            darwin: &darwin_stops,
        });
        if without_row.contains(&train.train_uid) && !profile.has_data() {
            continue;
        }
        profile.darwin_fill.record();
        out.insert(train.train_uid.clone(), profile);
    }
    Ok(out)
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use crate::data::stop_board::StopBoard;
    use schedule_query::CallingPointKind;

    #[test]
    fn options_gets_its_own_smaller_replan_budget() {
        let config = LiveConfig::default();
        assert_eq!(config.max_replans_for("fastest"), 3);
        assert_eq!(config.max_replans_for("options"), 1);
    }

    fn date() -> NaiveDate {
        NaiveDate::from_ymd_opt(2026, 9, 28).unwrap()
    }

    /// 2026-09-28 is BST: local = UTC + 1.
    fn utc(minute: u32) -> DateTime<Utc> {
        service_instant(date(), minute).unwrap()
    }

    fn stop(tiploc: &str, arr: Option<u32>, dep: Option<u32>) -> JourneyStop {
        let mut s = crate::data::journey::test_support::stop(
            "ZZZ",
            tiploc,
            CallingPointKind::Intermediate,
            None,
        );
        s.timetable.working_minute_arrival = arr.map(utc);
        s.timetable.working_minute_departure = dep.map(utc);
        s.stop_status = StopStatus::Scheduled;
        s
    }

    fn conn(uid: &str, from: &str, to: &str, dep: u32, arr: u32) -> Connection {
        Connection {
            operator: schedule_query::OperatorId::UNKNOWN,
            uid: uid.to_string().into(),
            from_tiploc: from.to_string().into(),
            to_tiploc: to.to_string().into(),
            departure_min: dep,
            arrival_min: arr,
            working_departure_min: dep,
            working_arrival_min: arr,
            can_board: true,
            can_alight: true,
        }
    }

    /// A -> B -> C -> D at 08:00/08:10-08:11/08:20-08:21/08:30.
    fn chain() -> Vec<Connection> {
        vec![
            conn("U1", "A", "B", 480, 490),
            conn("U1", "B", "C", 491, 500),
            conn("U1", "C", "D", 501, 510),
        ]
    }

    fn stops() -> Vec<JourneyStop> {
        vec![
            stop("A", None, Some(480)),
            stop("B", Some(490), Some(491)),
            stop("C", Some(500), Some(501)),
            stop("D", Some(510), None),
        ]
    }

    fn profile(stops: &[JourneyStop], status: Option<&str>, reasons: &[ReasonRow]) -> TrainLive {
        train_live(TrainLiveInput {
            date: date(),
            stops,
            status,
            state_updated_at: None,
            reasons,
            darwin: &[],
        })
    }

    fn evaluate(live: &TrainLive) -> Vec<ChainPoint> {
        let chain = chain();
        let refs: Vec<&Connection> = chain.iter().collect();
        evaluate_chain(&refs, live)
    }

    fn board(etd: &str, delay: Option<i32>, cancelled: bool) -> StopBoard {
        StopBoard {
            delay_reason: Some("a signalling fault".to_string()),
            cancel_reason: cancelled.then(|| "a points failure".to_string()),
            is_cancelled: cancelled,
            delay_minutes: delay,
            estimated: etd.to_string(),
            observed_at: "2026-09-28T07:00:00Z".parse().unwrap(),
        }
    }

    #[test]
    fn nothing_known_changes_nothing() {
        let live = profile(&stops(), None, &[]);
        assert!(!live.has_data());
        assert_eq!(adjusted_connections("U1", &evaluate(&live)), None);
    }

    #[test]
    fn a_whole_cancellation_withdraws_every_connection() {
        let live = profile(&stops(), Some("cancelled"), &[]);
        assert!(evaluate(&live).iter().all(|p| !p.boards && !p.alights));
        assert_eq!(adjusted_connections("U1", &evaluate(&live)), Some(vec![]));
    }

    #[test]
    fn a_cancellation_reason_without_a_state_row_cancels_but_a_running_state_does_not() {
        let reasons = [ReasonRow {
            msg_type: "0002".to_string(),
            reason_code: "TG".to_string(),
            canx_type: Some("AT ORIGIN".to_string()),
            tiploc: None,
        }];
        let live = profile(&stops(), None, &reasons);
        assert_eq!(adjusted_connections("U1", &evaluate(&live)), Some(vec![]));
        assert!(live.trust_cancel_reason.is_some());
        // Reinstated: the state row says it is running again.
        let live = profile(&stops(), Some("en_route"), &reasons);
        assert_eq!(adjusted_connections("U1", &evaluate(&live)), None);
    }

    #[test]
    fn an_en_route_cancellation_terminates_the_train_short() {
        let reasons = [ReasonRow {
            msg_type: "0002".to_string(),
            reason_code: "TG".to_string(),
            canx_type: Some("EN ROUTE".to_string()),
            tiploc: Some("C".to_string()),
        }];
        let live = profile(&stops(), Some("en_route"), &reasons);
        let adjusted = adjusted_connections("U1", &evaluate(&live)).unwrap();
        assert_eq!(
            adjusted,
            vec![
                conn("U1", "A", "B", 480, 490),
                conn("U1", "B", "C", 491, 500)
            ],
            "calls up to and including C remain; C -> D is withdrawn"
        );
    }

    #[test]
    fn a_change_of_origin_removes_the_calls_before_the_new_origin() {
        let reasons = [ReasonRow {
            msg_type: "0006".to_string(),
            reason_code: "TG".to_string(),
            canx_type: None,
            tiploc: Some("B".to_string()),
        }];
        let live = profile(&stops(), Some("en_route"), &reasons);
        let adjusted = adjusted_connections("U1", &evaluate(&live)).unwrap();
        assert_eq!(
            adjusted,
            vec![
                conn("U1", "B", "C", 491, 500),
                conn("U1", "C", "D", 501, 510)
            ]
        );
    }

    #[test]
    fn a_darwin_skipped_call_is_bridged_not_boardable() {
        let mut stops = stops();
        stops[2].stop_status = StopStatus::Skipped;
        let live = profile(&stops, None, &[]);
        let adjusted = adjusted_connections("U1", &evaluate(&live)).unwrap();
        assert_eq!(
            adjusted,
            vec![
                conn("U1", "A", "B", 480, 490),
                conn("U1", "B", "D", 491, 510)
            ]
        );
    }

    #[test]
    fn a_board_etd_delay_shifts_the_departure_and_propagates_forward_only() {
        let mut stops = stops();
        stops[1].board = Some(board("08:21", Some(10), false));
        stops[1].platform = Some("4".to_string());
        let live = profile(&stops, None, &[]);
        let points = evaluate(&live);
        // A: untouched (before the first known delay).
        assert_eq!(points[0].live_dep, Some(480));
        // B departs 10 late; C and D inherit it.
        assert_eq!(points[1].live_dep, Some(501));
        assert_eq!(points[2].live_arr, Some(510));
        assert_eq!(points[3].live_arr, Some(520));
        let adjusted = adjusted_connections("U1", &points).unwrap();
        // Live minutes to plan on; the working minutes stay the timetable's.
        assert_eq!(
            adjusted[1],
            Connection {
                working_departure_min: 491,
                working_arrival_min: 500,
                ..conn("U1", "B", "C", 501, 510)
            }
        );
    }

    #[test]
    fn a_trust_actual_departure_wins_and_early_running_clamps_to_zero() {
        let mut stops = stops();
        // As the journey overlay leaves them: each actual with the delay
        // measured from its own TRUST report.
        stops[0].actual_departure = Some(utc(478));
        stops[0].last_event_type = Some("DEPARTURE".to_string());
        stops[0].delay_minutes = Some(-2);
        stops[1].actual_arrival = Some(utc(497));
        stops[1].last_event_type = Some("ARRIVAL".to_string());
        stops[1].delay_minutes = Some(7);
        let live = profile(&stops, Some("en_route"), &[]);
        let points = evaluate(&live);
        assert_eq!(points[0].dep_delay, Some(0));
        assert_eq!(points[1].arr_delay, Some(7));
        assert_eq!(
            points[1].live_dep,
            Some(498),
            "departs no earlier than it arrived"
        );
    }

    /// A reported call's delay is the one measured from that TRUST report's
    /// own fields, never its actual time against the CIF (public or working)
    /// time: under TRUST's hour-skewed timestamps the latter would read an
    /// on-time train as an hour late.
    #[test]
    fn a_reported_delay_never_diffs_a_trust_actual_against_a_cif_time() {
        let mut stops = stops();
        stops[0].actual_departure = Some(utc(480 + 60));
        stops[0].last_event_type = Some("DEPARTURE".to_string());
        stops[0].delay_minutes = Some(0);
        stops[1].actual_arrival = Some(utc(490 + 60));
        stops[1].last_event_type = Some("ARRIVAL".to_string());
        stops[1].delay_minutes = None;
        let live = profile(&stops, Some("en_route"), &[]);
        let points = evaluate(&live);
        assert_eq!(points[0].dep_delay, Some(0));
        assert_eq!(
            points[1].arr_delay,
            Some(0),
            "no TRUST delay at B: the delay carried from A, not 60"
        );
    }

    /// Estimates are compared with the public time: running 3 late on the
    /// working timetable into a call whose public arrival is 2 minutes
    /// later is 1 late on the timetable passengers are sold.
    #[test]
    fn an_estimate_is_measured_against_the_public_time() {
        let mut stops = stops();
        stops[3].timetable.public_arrival = Some(utc(512));
        stops[3].estimated_arrival = Some(utc(513));
        let live = profile(&stops, Some("en_route"), &[]);
        let points = evaluate(&live);
        assert_eq!(points[3].arr_delay, Some(1));
    }

    #[test]
    fn a_board_cancelled_departure_cannot_be_boarded_but_the_train_may_still_arrive() {
        let mut stops = stops();
        stops[1].board = Some(board("Cancelled", None, true));
        let live = profile(&stops, None, &[]);
        let sides = |live: &TrainLive| -> Vec<(bool, bool)> {
            evaluate(live)
                .iter()
                .map(|p| (p.boards, p.alights))
                .collect()
        };
        let whole = (true, true);
        assert_eq!(sides(&live), [whole, (false, true), whole, whole]);
        assert_eq!(
            adjusted_connections("U1", &evaluate(&live)),
            Some(vec![
                conn("U1", "A", "B", 480, 490),
                Connection {
                    can_board: false,
                    ..conn("U1", "B", "C", 491, 500)
                },
                conn("U1", "C", "D", 501, 510),
            ])
        );

        // TRUST reports the train arriving: still so.
        stops[1].actual_arrival = Some(utc(490));
        stops[1].last_event_type = Some("ARRIVAL".to_string());
        stops[1].delay_minutes = Some(0);
        let live = profile_with_darwin(&stops, &darwin_with_cancelled(&stops, &["B", "C", "D"]));
        let gone = (false, false);
        assert_eq!(sides(&live), [whole, (false, true), gone, gone]);
    }

    /// The train ends at B: the departure boards at B and C both show it
    /// cancelled, and Darwin has cancelled C and D. Getting off at B works;
    /// at C it does not. Darwin counts for a saved journey only where a board
    /// agrees, and for a planned one always.
    #[test]
    fn where_a_train_ends_short_only_the_calls_after_it_cannot_be_reached() {
        let mut stops = stops();
        for index in [1, 2] {
            stops[index].board = Some(board("Cancelled", None, true));
        }
        let calls = crate::data::trip_plan_darwin::test_support::train_calls(&[
            ("A", "", "08:00", false),
            ("B", "08:10", "08:11", false),
            ("C", "08:20", "08:21", true),
            ("D", "08:30", "", true),
        ]);
        for (darwin, reaches_d) in [
            (DarwinUse::BoardCancellations, true),
            (DarwinUse::Times, true),
            (DarwinUse::TimesAndCancellations, false),
        ] {
            let live = profile_with_darwin(&stops, &darwin.resolve(&stops, &calls));
            let alights: Vec<bool> = evaluate(&live).iter().map(|p| p.alights).collect();
            assert_eq!(alights, [true, true, false, reaches_d], "{darwin:?}");
            let boards: Vec<bool> = evaluate(&live).iter().map(|p| p.boards).collect();
            assert_eq!(boards, [true, false, false, reaches_d], "{darwin:?}");

            let (feasible, leg, invalidated) = annotated_leg(("A", "B"), (480, 490), live.clone());
            assert!(!leg.expect("live data").cancelled, "{darwin:?}");
            assert_eq!((feasible, invalidated), (Some(true), false), "{darwin:?}");
            let (feasible, leg, _) = annotated_leg(("A", "C"), (480, 500), live);
            assert!(leg.expect("live data").cancelled, "{darwin:?}");
            assert_eq!(feasible, Some(false), "{darwin:?}");
        }
    }

    /// A failed read is not "Darwin has no record": the board's cancellation
    /// counts for alighting, so a real break is not ended by it. With no
    /// record, it does not.
    #[tokio::test]
    async fn after_a_failed_push_port_read_a_cancelled_board_counts_for_alighting() {
        // Nothing listens there: the read fails.
        let pool = sqlx::postgres::PgPoolOptions::new()
            .acquire_timeout(std::time::Duration::from_millis(200))
            .connect_lazy("postgres://nobody@127.0.0.1:1/none")
            .unwrap();
        let mut trains = Vec::new();
        add_trains_without_rows(&mut trains, &["U1".to_string()]);
        let mut stops = stops();
        stops[2].board = Some(board("Cancelled", None, true));
        let built = [Ok(Some(stops.clone()))];
        let no_record = HashMap::new();
        for darwin in [
            DarwinUse::BoardCancellations,
            DarwinUse::Times,
            DarwinUse::TimesAndCancellations,
        ] {
            let failed = darwin_calls_for(&pool, date(), &trains, &built, darwin).await;
            assert!(failed.is_none(), "{darwin:?}");
            let alights = |stops: &[JourneyStop], calls| -> Vec<bool> {
                let live = profile_with_darwin(stops, &darwin_stops(darwin, "U1", stops, calls));
                evaluate(&live).iter().map(|p| p.alights).collect()
            };
            assert_eq!(
                alights(&stops, failed.as_ref()),
                [true, true, false, true],
                "{darwin:?}"
            );
            assert_eq!(alights(&stops, Some(&no_record)), [true; 4], "{darwin:?}");
            // TRUST has reported the train arriving there: it did.
            let mut arrived = stops.clone();
            arrived[2].actual_arrival = Some(utc(500));
            assert_eq!(alights(&arrived, failed.as_ref()), [true; 4], "{darwin:?}");
        }
        // Switched off, nothing is read, so nothing fails.
        let off = darwin_calls_for(&pool, date(), &trains, &built, DarwinUse::Off).await;
        assert!(off.is_some_and(|calls| calls.is_empty()));
    }

    #[test]
    fn only_a_board_cancelled_train_is_read_from_the_push_port_for_a_saved_journey() {
        let mut stops = stops();
        assert!(!DarwinUse::BoardCancellations.reads(&stops));
        stops[1].board = Some(board("Cancelled", None, true));
        assert!(DarwinUse::BoardCancellations.reads(&stops));
        assert!(!DarwinUse::Off.reads(&stops));
        // Left since: the board row is out of date.
        stops[1].actual_departure = Some(utc(491));
        assert!(!DarwinUse::BoardCancellations.reads(&stops));
    }

    /// A -> B on U1 (08:00-08:10), change at B (default 5 minutes), B -> C on
    /// U2 (08:20-08:40), planned from 07:50 with "now" 07:50.
    fn two_leg_plan_with_u1_late_by(delay: i32) -> (Vec<SegmentResult>, bool) {
        let connections = vec![
            conn("U1", "A", "B", 480, 490),
            conn("U2", "B", "C", 500, 520),
        ];
        let mut interchange = InterchangeData {
            station_of_crs: HashMap::new(),
            modal_change: schedule_query::ModalChangeBuffer::default(),
            change_time_by_tiploc: HashMap::new(),
            tiploc_to_crs: HashMap::new(),
            crs_to_tiplocs: HashMap::new(),
            fixed_links_from_crs: HashMap::new(),
        };
        for (crs, tiploc) in [("AAA", "A"), ("BBB", "B"), ("CCC", "C")] {
            interchange
                .tiploc_to_crs
                .insert(tiploc.to_string(), crs.to_string());
            interchange
                .crs_to_tiplocs
                .insert(crs.to_string(), vec![tiploc.to_string()]);
        }
        let mut segments = crate::data::trip_planning_itinerary::plan_via_waypoints(
            &connections,
            &interchange,
            date(),
            "AAA",
            &[],
            "CCC",
            NaiveTime::from_hms_opt(7, 50, 0).unwrap(),
            "fastest",
            2,
        )
        .unwrap();
        let mut stops = vec![stop("A", None, Some(480)), stop("B", Some(490), None)];
        stops[0].board = Some(board("x", Some(delay), false));
        let lives = HashMap::from([("U1".to_string(), profile(&stops, None, &[]))]);
        let chains = chains_for(&connections, &HashSet::from(["U1".to_string()]));
        let config = LiveConfig::default();
        annotate(
            &mut segments,
            &LiveContext {
                date: date(),
                now: utc(470),
                config: &config,
                interchange: &interchange,
                chains: &chains,
                lives: &lives,
                snapshot: None,
                overlaid: &HashSet::new(),
                overlaid_read: &HashSet::new(),
                change_extra_minutes: 0,
            },
        );
        let invalidated = plan_invalidated(&segments, &interchange, 0);
        (segments, invalidated)
    }

    #[test]
    fn a_late_plan_that_still_connects_is_annotated_not_invalidated() {
        let (segments, invalidated) = two_leg_plan_with_u1_late_by(3);
        assert!(!invalidated);
        let itinerary = &segments[0].itineraries[0];
        assert_eq!(itinerary.live_feasible, Some(true));
        let PlannedLeg::Train {
            live: Some(Some(live)),
            scheduled_departure,
            ..
        } = &itinerary.legs[0]
        else {
            panic!("expected an annotated train leg: {:?}", itinerary.legs[0]);
        };
        assert_eq!(live.status, "Late");
        assert_eq!(live.delay_minutes, Some(3));
        assert_eq!(live.reason.as_deref(), Some("a signalling fault"));
        assert_eq!(live.reason_source, Some("darwin"));
        assert_eq!(
            *scheduled_departure,
            NaiveTime::from_hms_opt(8, 0, 0).unwrap()
        );
        let PlannedLeg::Train {
            live: Some(onward), ..
        } = &itinerary.legs[1]
        else {
            panic!("expected a train leg");
        };
        assert!(onward.is_none(), "no live record for U2");
    }

    #[test]
    fn a_delay_that_breaks_the_change_invalidates_the_plan() {
        // 8 late: arrives B 08:18, ready 08:23, after U2's 08:20.
        let (segments, invalidated) = two_leg_plan_with_u1_late_by(8);
        assert!(invalidated);
        assert_eq!(segments[0].itineraries[0].live_feasible, Some(false));
    }

    /// Arrive-by: U1 (A 08:00 -> B 08:10) is planned to arrive by 08:12. On
    /// time it makes it; 5 minutes late it does not, which marks the
    /// itinerary `liveFeasible: false` -- and that is what re-plans.
    #[test]
    fn a_delay_past_an_arrive_by_deadline_makes_the_plan_infeasible() {
        use crate::data::trip_planning_itinerary::{
            AvoidLists, SegmentSearch, TimeBound, TripPlanInput, plan_trip,
        };
        let connections = vec![conn("U1", "A", "B", 480, 490)];
        let mut interchange = InterchangeData {
            station_of_crs: HashMap::new(),
            modal_change: schedule_query::ModalChangeBuffer::default(),
            change_time_by_tiploc: HashMap::new(),
            tiploc_to_crs: HashMap::new(),
            crs_to_tiplocs: HashMap::new(),
            fixed_links_from_crs: HashMap::new(),
        };
        for (crs, tiploc) in [("AAA", "A"), ("BBB", "B")] {
            interchange
                .tiploc_to_crs
                .insert(tiploc.to_string(), crs.to_string());
            interchange
                .crs_to_tiplocs
                .insert(crs.to_string(), vec![tiploc.to_string()]);
        }
        let annotated = |delay: i32| {
            let mut segments = plan_trip(&TripPlanInput {
                search: SegmentSearch {
                    series: None,
                    count: None,
                    prefer: None,
                    connections: &connections,
                    interchange: &interchange,
                    date: date(),
                    results: "fastest",
                    max_changes: 2,
                    overlay: None,
                    restrictions: None,
                    alternatives: false,
                },
                passes: None,
                avoid: &AvoidLists::default(),
                origin_crs: "AAA",
                waypoints: &[],
                waypoint_codes: None,
                destination_crs: "BBB",
                vias: &[],
                via_search: None,
                time: TimeBound::ArriveBy(492),
            })
            .unwrap();
            let mut stops = vec![stop("A", None, Some(480)), stop("B", Some(490), None)];
            stops[0].board = Some(board("x", Some(delay), false));
            let lives = HashMap::from([("U1".to_string(), profile(&stops, None, &[]))]);
            let chains = chains_for(&connections, &HashSet::from(["U1".to_string()]));
            let config = LiveConfig::default();
            annotate(
                &mut segments,
                &LiveContext {
                    date: date(),
                    now: utc(470),
                    config: &config,
                    interchange: &interchange,
                    chains: &chains,
                    lives: &lives,
                    snapshot: None,
                    overlaid: &HashSet::new(),
                    overlaid_read: &HashSet::new(),
                    change_extra_minutes: 0,
                },
            );
            let invalidated = plan_invalidated(&segments, &interchange, 0);
            (segments, invalidated)
        };
        let (segments, invalidated) = annotated(0);
        assert_eq!(segments[0].itineraries[0].live_feasible, Some(true));
        assert!(!invalidated);
        let (segments, invalidated) = annotated(5);
        assert_eq!(segments[0].itineraries[0].arrival_min, 495);
        assert_eq!(segments[0].itineraries[0].live_feasible, Some(false));
        assert!(invalidated);
    }

    /// Depart-after: U1 (A 08:00 -> B 08:10) is 10 late in the snapshot, so a
    /// search from 08:06 finds it at 08:10. Read by itself it is 10 late
    /// (fine) or only 5 (it leaves at 08:05, before the time asked): the
    /// itinerary is then `liveFeasible: false`, and that is what re-plans.
    #[test]
    fn a_train_leaving_before_the_time_asked_makes_the_plan_infeasible() {
        use crate::data::trip_planning_itinerary::{
            AvoidLists, SegmentSearch, TimeBound, TripPlanInput, plan_trip,
        };
        let connections = vec![conn("U1", "A", "B", 480, 490)];
        let mut interchange = InterchangeData {
            station_of_crs: HashMap::new(),
            modal_change: schedule_query::ModalChangeBuffer::default(),
            change_time_by_tiploc: HashMap::new(),
            tiploc_to_crs: HashMap::new(),
            crs_to_tiplocs: HashMap::new(),
            fixed_links_from_crs: HashMap::new(),
        };
        for (crs, tiploc) in [("AAA", "A"), ("BBB", "B")] {
            interchange
                .tiploc_to_crs
                .insert(tiploc.to_string(), crs.to_string());
            interchange
                .crs_to_tiplocs
                .insert(crs.to_string(), vec![tiploc.to_string()]);
        }
        let snapshot = snapshot_of(&connections, &[("U1", en_route(10, None))]);
        let annotated = |delay: Option<i32>, horizon_minutes: i64| {
            let mut segments = plan_trip(&TripPlanInput {
                search: SegmentSearch {
                    series: None,
                    count: None,
                    prefer: None,
                    connections: &connections,
                    interchange: &interchange,
                    date: date(),
                    results: "fastest",
                    max_changes: 2,
                    overlay: Some(snapshot.overlay.as_ref()),
                    restrictions: None,
                    alternatives: false,
                },
                passes: None,
                avoid: &AvoidLists::default(),
                origin_crs: "AAA",
                waypoints: &[],
                waypoint_codes: None,
                destination_crs: "BBB",
                vias: &[],
                via_search: None,
                time: TimeBound::DepartAfter(486),
            })
            .unwrap();
            assert_eq!(segments[0].itineraries[0].departure_min, 490);
            let mut stops = vec![stop("A", None, Some(480)), stop("B", Some(490), None)];
            stops[0].board = Some(board("x", delay, false));
            let lives: HashMap<String, TrainLive> = delay
                .map(|_| ("U1".to_string(), profile(&stops, None, &[])))
                .into_iter()
                .collect();
            let chains = chains_for(&connections, &HashSet::from(["U1".to_string()]));
            let config = LiveConfig {
                horizon_minutes,
                ..LiveConfig::default()
            };
            annotate(
                &mut segments,
                &LiveContext {
                    date: date(),
                    now: utc(470),
                    config: &config,
                    interchange: &interchange,
                    chains: &chains,
                    lives: &lives,
                    snapshot: Some(&snapshot),
                    overlaid: snapshot.overlay.replaced_uids(),
                    overlaid_read: &HashSet::new(),
                    change_extra_minutes: 0,
                },
            );
            let invalidated = plan_invalidated(&segments, &interchange, 0);
            (segments, invalidated)
        };
        let (segments, invalidated) = annotated(Some(10), 180);
        assert_eq!(segments[0].itineraries[0].departure_min, 490);
        assert_eq!(segments[0].itineraries[0].live_feasible, Some(true));
        assert!(!invalidated);
        let (segments, invalidated) = annotated(Some(5), 180);
        assert_eq!(segments[0].itineraries[0].departure_min, 485);
        assert_eq!(segments[0].itineraries[0].live_feasible, Some(false));
        assert!(invalidated);

        // Past the live window it is not read by itself. The search still
        // had it 10 late, so its leg says so.
        let (segments, _) = annotated(None, 0);
        assert_eq!(segments[0].itineraries[0].departure_min, 490);
        let PlannedLeg::Train {
            live: Some(Some(live)),
            ..
        } = &segments[0].itineraries[0].legs[0]
        else {
            panic!("expected live data: {:?}", segments[0].itineraries[0].legs);
        };
        assert_eq!((live.status, live.delay_minutes), ("Late", Some(10)));
    }

    #[test]
    fn a_late_origin_train_that_became_catchable_is_noticed() {
        let connections = vec![conn("EARLY", "A", "B", 470, 490)];
        let chains = chains_for(&connections, &HashSet::from(["EARLY".to_string()]));
        let mut stops = vec![stop("A", None, Some(470)), stop("B", Some(490), None)];
        stops[0].board = Some(board("08:05", Some(15), false));
        let lives = HashMap::from([("EARLY".to_string(), profile(&stops, None, &[]))]);
        let seeds = ["EARLY".to_string()];
        let origin = ["A".to_string()];
        assert!(seed_became_catchable(&seeds, &chains, &lives, &origin, 480));
        assert!(!seed_became_catchable(
            &seeds, &chains, &lives, &origin, 490
        ));
    }

    #[test]
    fn origin_lookback_finds_the_latest_trains_before_depart_after() {
        let connections = vec![
            conn("OLD", "A", "B", 400, 410),
            conn("R1", "A", "B", 440, 450),
            conn("X", "Q", "B", 445, 455),
            conn("R2", "A", "B", 470, 480),
            conn("LATER", "A", "B", 480, 490),
        ];
        assert_eq!(
            origin_lookback_uids(&connections, &["A".to_string()], 480),
            vec!["R2".to_string(), "R1".to_string()]
        );
    }

    #[test]
    fn the_horizon_bounds_which_legs_get_live_data() {
        let config = LiveConfig::default();
        let now = utc(600);
        assert!(within_horizon(date(), 600, now, &config));
        assert!(within_horizon(date(), 600 + 180, now, &config));
        assert!(!within_horizon(date(), 600 + 181, now, &config));
        assert!(!within_horizon(date(), 600 - 121, now, &config));
    }

    #[test]
    fn service_minutes_round_trip_across_midnight() {
        assert_eq!(service_minute(date(), utc(1455)), Some(1455));
        assert_eq!(service_minute(date(), utc(0)), Some(0));
    }

    // -----------------------------------------------------------------------
    // The in-search snapshot (2026-10-22)
    // -----------------------------------------------------------------------

    fn en_route(delay: i32, event_minute: Option<u32>) -> SnapshotState {
        SnapshotState {
            status: Some("en_route".to_string()),
            delay_minutes: Some(delay),
            updated_at: Some(utc(470)),
            event_time: event_minute.map(utc),
            reasons: Vec::new(),
        }
    }

    fn snapshot_points(chain: &[Connection], state: &SnapshotState) -> Vec<ChainPoint> {
        let refs: Vec<&Connection> = chain.iter().collect();
        let live = snapshot_train_live(date(), &refs, state, &LiveConfig::default(), utc(475));
        evaluate_chain(&refs, &live)
    }

    fn times(points: &[ChainPoint]) -> Vec<(Option<u32>, Option<u32>)> {
        points.iter().map(|p| (p.live_arr, p.live_dep)).collect()
    }

    /// TRUST's delay is against the working time; the connections are on
    /// public times. B's public arrival is padded two minutes after its
    /// working one, so 5 late on the working timetable is 3 late on the
    /// public one. The train last reported leaving A (08:05, 5 late), so A
    /// keeps its timetable time.
    #[test]
    fn a_snapshot_delay_is_working_plus_delay_against_the_public_time_after_the_last_report() {
        let mut chain = chain();
        chain[0].working_arrival_min = 488;
        let points = snapshot_points(&chain, &en_route(5, Some(485)));
        assert_eq!(
            times(&points),
            [
                (None, Some(480)),
                (Some(493), Some(496)),
                (Some(505), Some(506)),
                (Some(515), None),
            ]
        );
        assert_eq!(points[1].arr_delay, Some(3));
        assert_eq!(points[1].dep_delay, Some(5));
        // With no report yet, every call is ahead.
        let points = snapshot_points(&chain, &en_route(5, None));
        assert_eq!(points[0].live_dep, Some(485));
    }

    #[test]
    fn early_running_and_stale_delays_change_nothing_but_cancellations_never_go_stale() {
        let chain = chain();
        let refs: Vec<&Connection> = chain.iter().collect();
        let config = LiveConfig::default();
        let early = snapshot_train_live(date(), &refs, &en_route(-4, None), &config, utc(475));
        assert!(adjusted_connections("U1", &evaluate_chain(&refs, &early)).is_none());
        let stale = snapshot_train_live(date(), &refs, &en_route(15, None), &config, utc(560));
        assert!(adjusted_connections("U1", &evaluate_chain(&refs, &stale)).is_none());

        let cancelled = SnapshotState {
            status: Some("cancelled".to_string()),
            updated_at: Some(utc(100)),
            ..SnapshotState::default()
        };
        let live = snapshot_train_live(date(), &refs, &cancelled, &config, utc(560));
        assert_eq!(
            adjusted_connections("U1", &evaluate_chain(&refs, &live)),
            Some(vec![])
        );

        // An EN ROUTE cancellation at C: the train terminates there.
        let cut = SnapshotState {
            reasons: vec![ReasonRow {
                msg_type: "0002".to_string(),
                reason_code: "TG".to_string(),
                canx_type: Some("EN ROUTE".to_string()),
                tiploc: Some("C".to_string()),
            }],
            ..en_route(0, None)
        };
        let live = snapshot_train_live(date(), &refs, &cut, &config, utc(475));
        let points = evaluate_chain(&refs, &live);
        assert_eq!(
            points.iter().map(|p| p.alights).collect::<Vec<_>>(),
            [true, true, true, false]
        );
    }

    fn snapshot_of(connections: &[Connection], states: &[(&str, SnapshotState)]) -> LiveSnapshot {
        let states: HashMap<String, SnapshotState> = states
            .iter()
            .map(|(uid, state)| ((*uid).to_string(), state.clone()))
            .collect();
        LiveSnapshot::build(
            connections,
            date(),
            &states,
            &LiveConfig::default(),
            utc(475),
        )
    }

    #[test]
    fn the_snapshot_keeps_only_the_trains_it_changes_and_a_train_read_one_by_one_wins() {
        let connections = vec![
            conn("U1", "A", "B", 480, 490),
            conn("U2", "B", "C", 500, 520),
            conn("U3", "B", "C", 510, 530),
        ];
        let snapshot = snapshot_of(
            &connections,
            &[("U1", en_route(12, None)), ("U2", en_route(0, None))],
        );
        assert_eq!(snapshot.trains(), 1);
        assert!(snapshot.overlay.replaced_uids().contains("U1"));
        assert_eq!(snapshot.overlay.replacements()[0].arrival_min, 502);

        // Nothing read: the snapshot as it is.
        let (overlay, withdrawn) =
            combined_overlay(Some(&snapshot), &HashMap::new(), &HashMap::new());
        assert_eq!(overlay.replacements(), snapshot.overlay.replacements());
        assert_eq!(withdrawn, 1);

        // U1 read one by one and on time (a fresh board says so): the
        // timetable again, not the snapshot's 12 late.
        let chains = chains_for(&connections, &HashSet::from(["U1".to_string()]));
        let on_time = HashMap::from([(
            "U1".to_string(),
            profile(
                &[stop("A", None, Some(480)), stop("B", Some(490), None)],
                None,
                &[],
            ),
        )]);
        let (overlay, withdrawn) = combined_overlay(Some(&snapshot), &chains, &on_time);
        assert!(overlay.is_empty(), "{overlay:?}");
        assert_eq!(withdrawn, 0);
    }

    /// The search ran on the snapshot's view of U1 (12 late); the per-train
    /// read then says 14. The leg's calls are found by the minutes it was
    /// planned on, its times restored to the timetable's, and its live
    /// status is the per-train read's.
    #[test]
    fn annotate_finds_a_leg_planned_on_the_snapshot_and_reports_the_better_read() {
        let connections = vec![
            conn("U1", "A", "B", 480, 490),
            conn("U2", "B", "C", 510, 530),
        ];
        let snapshot = snapshot_of(&connections, &[("U1", en_route(12, None))]);
        let mut interchange = InterchangeData {
            station_of_crs: HashMap::new(),
            modal_change: schedule_query::ModalChangeBuffer::default(),
            change_time_by_tiploc: HashMap::new(),
            tiploc_to_crs: HashMap::new(),
            crs_to_tiplocs: HashMap::new(),
            fixed_links_from_crs: HashMap::new(),
        };
        for (crs, tiploc) in [("AAA", "A"), ("BBB", "B"), ("CCC", "C")] {
            interchange
                .tiploc_to_crs
                .insert(tiploc.to_string(), crs.to_string());
            interchange
                .crs_to_tiplocs
                .insert(crs.to_string(), vec![tiploc.to_string()]);
        }
        let mut segments = crate::data::trip_planning_itinerary::plan_trip(
            &crate::data::trip_planning_itinerary::TripPlanInput {
                search: crate::data::trip_planning_itinerary::SegmentSearch {
                    series: None,
                    count: None,
                    prefer: None,
                    connections: &connections,
                    interchange: &interchange,
                    date: date(),
                    results: "fastest",
                    max_changes: 2,
                    overlay: Some(&snapshot.overlay),
                    restrictions: None,
                    alternatives: false,
                },
                passes: None,
                avoid: &crate::data::trip_planning_itinerary::AvoidLists::default(),
                origin_crs: "AAA",
                waypoints: &[],
                waypoint_codes: None,
                destination_crs: "CCC",
                vias: &[],
                via_search: None,
                time: crate::data::trip_planning_itinerary::TimeBound::DepartAfter(470),
            },
        )
        .unwrap();
        let PlannedLeg::Train { departure_min, .. } = &segments[0].itineraries[0].legs[0] else {
            panic!("a train leg first");
        };
        assert_eq!(*departure_min, 492, "planned on the snapshot's minutes");

        let mut stops = vec![stop("A", None, Some(480)), stop("B", Some(490), None)];
        stops[0].board = Some(board("x", Some(14), false));
        let lives = HashMap::from([("U1".to_string(), profile(&stops, None, &[]))]);
        let chains = chains_for(&connections, &HashSet::from(["U1".to_string()]));
        let config = LiveConfig::default();
        annotate(
            &mut segments,
            &LiveContext {
                date: date(),
                now: utc(470),
                config: &config,
                interchange: &interchange,
                chains: &chains,
                lives: &lives,
                snapshot: Some(&snapshot),
                overlaid: snapshot.overlay.replaced_uids(),
                overlaid_read: &HashSet::new(),
                change_extra_minutes: 0,
            },
        );
        let itinerary = &segments[0].itineraries[0];
        let PlannedLeg::Train {
            live: Some(Some(live)),
            departure_min,
            arrival_min,
            working_departure,
            ..
        } = &itinerary.legs[0]
        else {
            panic!("expected an annotated train leg: {:?}", itinerary.legs[0]);
        };
        assert_eq!(live.delay_minutes, Some(14));
        assert_eq!((*departure_min, *arrival_min), (494, 504));
        assert_eq!(
            *working_departure,
            NaiveTime::from_hms_opt(8, 0, 0).unwrap()
        );
        // 08:24 + 5 still makes the 08:30.
        assert_eq!(itinerary.live_feasible, Some(true));
    }

    /// U1 gets to B at 08:10, or 08:24 as it is late. The Tube on starts at
    /// 09:00 whatever the train does: `results=departures` waits for it.
    #[test]
    fn a_late_train_still_waits_for_the_ride_after_it_to_start() {
        use crate::data::trip_planning_itinerary::{
            AvoidLists, SegmentSearch, SeriesSearch, TimeBound, TripPlanInput, plan_trip,
        };
        let connections = vec![conn("U1", "A", "B", 480, 490)];
        let mut interchange = InterchangeData::default();
        for (crs, tiploc) in [("AAA", "A"), ("BBB", "B"), ("CCC", "C")] {
            interchange
                .tiploc_to_crs
                .insert(tiploc.to_string(), crs.to_string());
            interchange
                .crs_to_tiplocs
                .insert(crs.to_string(), vec![tiploc.to_string()]);
        }
        interchange.fixed_links_from_crs.insert(
            "BBB".to_string(),
            vec![schedule_query::FixedLink {
                mode: "TUBE".to_string(),
                to_crs: "CCC".to_string(),
                minutes: 10,
                valid_from: "0900".to_string(),
                valid_to: "2300".to_string(),
                days_mask: "1111111".to_string(),
                operator: schedule_query::OperatorId::UNKNOWN,
                only_without: schedule_query::OperatorId::UNKNOWN,
            }],
        );
        let mut segments = plan_trip(&TripPlanInput {
            search: SegmentSearch {
                series: Some(SeriesSearch::default()),
                count: None,
                prefer: None,
                connections: &connections,
                interchange: &interchange,
                date: date(),
                results: "options",
                max_changes: 2,
                overlay: None,
                restrictions: None,
                alternatives: false,
            },
            passes: None,
            avoid: &AvoidLists::default(),
            origin_crs: "AAA",
            waypoints: &[],
            waypoint_codes: None,
            destination_crs: "CCC",
            vias: &[],
            via_search: None,
            time: TimeBound::DepartAfter(470),
        })
        .unwrap();
        assert_eq!(segments[0].itineraries[0].arrival_min, 550);
        let mut stops = vec![stop("A", None, Some(480)), stop("B", Some(490), None)];
        stops[0].board = Some(board("x", Some(14), false));
        annotate(
            &mut segments,
            &LiveContext {
                date: date(),
                now: utc(470),
                config: &LiveConfig::default(),
                interchange: &interchange,
                chains: &chains_for(&connections, &HashSet::from(["U1".to_string()])),
                lives: &HashMap::from([("U1".to_string(), profile(&stops, None, &[]))]),
                snapshot: None,
                overlaid: &HashSet::new(),
                overlaid_read: &HashSet::new(),
                change_extra_minutes: 0,
            },
        );
        let itinerary = &segments[0].itineraries[0];
        assert_eq!((itinerary.departure_min, itinerary.arrival_min), (494, 550));
        assert_eq!(itinerary.live_feasible, Some(true));
    }

    // -----------------------------------------------------------------------
    // DS-141: a change that relies on a late onward train
    // -----------------------------------------------------------------------

    #[test]
    fn late_departure_slack_flags_only_a_change_the_timetable_would_fail() {
        // Ready 08:10, change 5. Booked 08:12, due 08:22: flagged, 3 short.
        assert_eq!(late_departure_slack(492, 502, 490, 5), Some(-3));
        // Booked exactly at ready + change: works on time, not flagged.
        assert_eq!(late_departure_slack(495, 505, 490, 5), None);
        // Booked with room, and late too: not flagged.
        assert_eq!(late_departure_slack(500, 510, 490, 5), None);
        // Fails on live times as well: infeasible, not flagged.
        assert_eq!(late_departure_slack(492, 494, 490, 5), None);
    }

    /// U1 A 08:00 -> B 08:10, then U2 B -> C booked at `u2_booked` (B has
    /// the default 5-minute change, so it needs 08:15). The snapshot has U2
    /// running `u2_delay` late; `u2_read` is a later per-train read of it.
    /// Returns the itinerary's `liveFeasible` and U2's `live`.
    fn plan_onto_late_u2(
        u2_booked: u32,
        u2_delay: i32,
        u2_read: Option<i32>,
    ) -> (Option<bool>, Option<Box<LegLive>>) {
        let connections = vec![
            conn("U1", "A", "B", 480, 490),
            conn("U2", "B", "C", u2_booked, u2_booked + 18),
        ];
        let snapshot = snapshot_of(&connections, &[("U2", en_route(u2_delay, None))]);
        let mut interchange = InterchangeData {
            station_of_crs: HashMap::new(),
            modal_change: schedule_query::ModalChangeBuffer::default(),
            change_time_by_tiploc: HashMap::new(),
            tiploc_to_crs: HashMap::new(),
            crs_to_tiplocs: HashMap::new(),
            fixed_links_from_crs: HashMap::new(),
        };
        for (crs, tiploc) in [("AAA", "A"), ("BBB", "B"), ("CCC", "C")] {
            interchange
                .tiploc_to_crs
                .insert(tiploc.to_string(), crs.to_string());
            interchange
                .crs_to_tiplocs
                .insert(crs.to_string(), vec![tiploc.to_string()]);
        }
        let mut segments = crate::data::trip_planning_itinerary::plan_trip(
            &crate::data::trip_planning_itinerary::TripPlanInput {
                search: crate::data::trip_planning_itinerary::SegmentSearch {
                    series: None,
                    count: None,
                    prefer: None,
                    connections: &connections,
                    interchange: &interchange,
                    date: date(),
                    results: "fastest",
                    max_changes: 2,
                    overlay: Some(&snapshot.overlay),
                    restrictions: None,
                    alternatives: false,
                },
                passes: None,
                avoid: &crate::data::trip_planning_itinerary::AvoidLists::default(),
                origin_crs: "AAA",
                waypoints: &[],
                waypoint_codes: None,
                destination_crs: "CCC",
                vias: &[],
                via_search: None,
                time: crate::data::trip_planning_itinerary::TimeBound::DepartAfter(470),
            },
        )
        .unwrap();
        let mut lives = HashMap::new();
        let mut chains = HashMap::new();
        if let Some(delay) = u2_read {
            let mut stops = vec![
                stop("B", None, Some(u2_booked)),
                stop("C", Some(u2_booked + 18), None),
            ];
            stops[0].board = Some(board("x", Some(delay), false));
            lives.insert("U2".to_string(), profile(&stops, None, &[]));
            chains = chains_for(&connections, &HashSet::from(["U2".to_string()]));
        }
        let config = LiveConfig::default();
        annotate(
            &mut segments,
            &LiveContext {
                date: date(),
                now: utc(470),
                config: &config,
                interchange: &interchange,
                chains: &chains,
                lives: &lives,
                snapshot: Some(&snapshot),
                overlaid: snapshot.overlay.replaced_uids(),
                overlaid_read: &HashSet::new(),
                change_extra_minutes: 0,
            },
        );
        let itinerary = &segments[0].itineraries[0];
        match &itinerary.legs[..] {
            [_, PlannedLeg::Train { live, .. }] => {
                (itinerary.live_feasible, live.clone().flatten())
            }
            legs => panic!("expected two train legs: {legs:?}"),
        }
    }

    #[test]
    fn a_change_made_only_by_a_late_onward_train_is_flagged() {
        let (feasible, onward) = plan_onto_late_u2(492, 10, None);
        assert_eq!(feasible, Some(true));
        let onward = onward.expect("U2 has live data");
        assert_eq!(onward.interchange_feasible, Some(true));
        assert_eq!(
            onward.relies_on_late_departure,
            Some(LateDepartureReliance {
                scheduled_departure: NaiveTime::from_hms_opt(8, 12, 0).unwrap(),
                expected_departure: NaiveTime::from_hms_opt(8, 22, 0).unwrap(),
                delay_minutes: 10,
                slack_if_on_time_minutes: -3,
            })
        );
        let json = serde_json::to_value(&onward).unwrap();
        assert_eq!(
            json["reliesOnLateDeparture"],
            serde_json::json!({
                "scheduledDeparture": "08:12:00",
                "expectedDeparture": "08:22:00",
                "delayMinutes": 10,
                "slackIfOnTimeMinutes": -3,
            })
        );
    }

    #[test]
    fn a_late_onward_train_the_change_makes_on_time_anyway_is_not_flagged() {
        // Booked 08:20 (5 minutes over the change), 10 late.
        let (feasible, onward) = plan_onto_late_u2(500, 10, None);
        assert_eq!(feasible, Some(true));
        let onward = onward.expect("U2 has live data");
        assert_eq!(onward.delay_minutes, Some(10));
        assert_eq!(onward.relies_on_late_departure, None);
        let json = serde_json::to_value(&onward).unwrap();
        assert!(json.get("reliesOnLateDeparture").is_none(), "{json}");
    }

    /// The per-train read says the delay has shrunk: still enough (4 late,
    /// due 08:16, ready 08:15) and still flagged on the read's times; too
    /// little (2 late) and the change fails, which is an infeasible plan
    /// (re-planned), not a reliance.
    #[test]
    fn a_shrinking_delay_keeps_the_flag_until_the_change_fails() {
        let (feasible, onward) = plan_onto_late_u2(492, 10, Some(4));
        assert_eq!(feasible, Some(true));
        let reliance = onward.unwrap().relies_on_late_departure.unwrap();
        assert_eq!(
            reliance.expected_departure,
            NaiveTime::from_hms_opt(8, 16, 0).unwrap()
        );
        assert_eq!(
            (reliance.delay_minutes, reliance.slack_if_on_time_minutes),
            (4, -3)
        );

        let (feasible, onward) = plan_onto_late_u2(492, 10, Some(2));
        assert_eq!(feasible, Some(false));
        let onward = onward.unwrap();
        assert_eq!(onward.interchange_feasible, Some(false));
        assert_eq!(onward.relies_on_late_departure, None);
    }

    // --- Three-leg plans: delays chain along the legs (DS-591) ---

    /// A -> B on U1 (08:00-08:10), B -> C on U2 (08:20-08:40), C -> D on U3
    /// (08:50-09:10); five minutes to change at each. `u1`/`u2` are the
    /// delays Darwin's boards give the first two trains at their boarding
    /// stops (carried to their arrivals); U3 reads on time.
    fn three_leg_plan(u1: i32, u2: i32) -> (Vec<SegmentResult>, bool) {
        let connections = vec![
            conn("U1", "A", "B", 480, 490),
            conn("U2", "B", "C", 500, 520),
            conn("U3", "C", "D", 530, 550),
        ];
        let mut interchange = InterchangeData {
            station_of_crs: HashMap::new(),
            modal_change: schedule_query::ModalChangeBuffer::default(),
            change_time_by_tiploc: HashMap::new(),
            tiploc_to_crs: HashMap::new(),
            crs_to_tiplocs: HashMap::new(),
            fixed_links_from_crs: HashMap::new(),
        };
        for (crs, tiploc) in [("AAA", "A"), ("BBB", "B"), ("CCC", "C"), ("DDD", "D")] {
            interchange
                .tiploc_to_crs
                .insert(tiploc.to_string(), crs.to_string());
            interchange
                .crs_to_tiplocs
                .insert(crs.to_string(), vec![tiploc.to_string()]);
        }
        let mut segments = crate::data::trip_planning_itinerary::plan_via_waypoints(
            &connections,
            &interchange,
            date(),
            "AAA",
            &[],
            "DDD",
            NaiveTime::from_hms_opt(7, 50, 0).unwrap(),
            "fastest",
            3,
        )
        .unwrap();
        let mut lives = HashMap::new();
        for (uid, from, to, dep, arr, delay) in [
            ("U1", "A", "B", 480, 490, u1),
            ("U2", "B", "C", 500, 520, u2),
            ("U3", "C", "D", 530, 550, 0),
        ] {
            let mut stops = vec![stop(from, None, Some(dep)), stop(to, Some(arr), None)];
            stops[0].board = Some(board("x", Some(delay), false));
            lives.insert(uid.to_string(), profile(&stops, None, &[]));
        }
        let chains = chains_for(
            &connections,
            &HashSet::from(["U1".to_string(), "U2".to_string(), "U3".to_string()]),
        );
        let config = LiveConfig::default();
        annotate(
            &mut segments,
            &LiveContext {
                date: date(),
                now: utc(470),
                config: &config,
                interchange: &interchange,
                chains: &chains,
                lives: &lives,
                snapshot: None,
                overlaid: &HashSet::new(),
                overlaid_read: &HashSet::new(),
                change_extra_minutes: 0,
            },
        );
        let invalidated = plan_invalidated(&segments, &interchange, 0);
        (segments, invalidated)
    }

    /// Each train leg's `live`, in order.
    fn leg_lives(segments: &[SegmentResult]) -> Vec<LegLive> {
        segments[0].itineraries[0]
            .legs
            .iter()
            .map(|leg| match leg {
                PlannedLeg::Train { live, .. } => live
                    .clone()
                    .flatten()
                    .map(|l| *l)
                    .expect("a train leg with live data"),
                other @ PlannedLeg::Transfer { .. } => panic!("expected a train leg: {other:?}"),
            })
            .collect()
    }

    #[test]
    fn a_three_leg_plan_whose_delays_all_fit_stays_feasible_and_chains_the_arrivals() {
        // U1 4 late into B (08:14, ready 08:19 for the 08:20); U2 5 late
        // into C (08:45, ready 08:50 for the 08:50).
        let (segments, invalidated) = three_leg_plan(4, 5);
        assert!(!invalidated);
        assert_eq!(segments[0].itineraries[0].live_feasible, Some(true));
        let lives = leg_lives(&segments);
        assert_eq!(lives[0].arrival_delay_minutes, Some(4));
        assert_eq!(lives[1].arrival_delay_minutes, Some(5));
        assert_eq!(lives[1].interchange_feasible, Some(true));
        assert_eq!(lives[2].interchange_feasible, Some(true));
    }

    #[test]
    fn the_second_change_of_a_three_leg_plan_fails_on_its_own_train_though_the_first_holds() {
        // U2 6 late into C: 08:46 + 5 is after the 08:50, though U1's
        // change onto U2 is fine.
        let (segments, invalidated) = three_leg_plan(4, 6);
        assert!(invalidated);
        assert_eq!(segments[0].itineraries[0].live_feasible, Some(false));
        let lives = leg_lives(&segments);
        assert_eq!(lives[1].interchange_feasible, Some(true));
        assert_eq!(lives[2].interchange_feasible, Some(false));
    }

    #[test]
    fn a_late_first_train_breaks_the_first_change_of_a_three_leg_plan_even_with_a_late_second() {
        // U1 10 late (in 08:20, ready 08:25): U2 5 late leaves 08:25, which
        // works (and is flagged as relying on lateness).
        let (segments, invalidated) = three_leg_plan(10, 5);
        assert!(!invalidated);
        let lives = leg_lives(&segments);
        assert_eq!(lives[1].interchange_feasible, Some(true));
        assert!(lives[1].relies_on_late_departure.is_some());
        // One minute later in it does not.
        let (segments, invalidated) = three_leg_plan(11, 5);
        assert!(invalidated);
        assert_eq!(leg_lives(&segments)[1].interchange_feasible, Some(false));
    }

    // --- Darwin Push Port times in a profile (DS-591) ---

    fn darwin_stop() -> StopDarwin {
        StopDarwin::default()
    }

    fn profile_with_darwin(stops: &[JourneyStop], darwin: &[Option<StopDarwin>]) -> TrainLive {
        train_live(TrainLiveInput {
            date: date(),
            stops,
            status: None,
            state_updated_at: None,
            reasons: &[],
            darwin,
        })
    }

    fn arr_delays(live: &TrainLive) -> Vec<Option<i32>> {
        evaluate(live).iter().map(|p| p.arr_delay).collect()
    }

    #[test]
    fn a_darwin_forecast_fills_a_train_trust_has_no_state_for() {
        // No TRUST state: no estimates on the stops. Darwin forecasts B
        // seven minutes late.
        let darwin = vec![
            None,
            Some(StopDarwin {
                arrival_forecast: Some(utc(497)),
                departure_forecast: Some(utc(498)),
                ..darwin_stop()
            }),
            None,
            None,
        ];
        let live = profile_with_darwin(&stops(), &darwin);
        assert!(live.has_data());
        assert_eq!(
            live.darwin_fill,
            DarwinFill {
                actuals: false,
                forecasts: true
            }
        );
        // Carried forward from B to the calls ahead, as any delay is.
        assert_eq!(arr_delays(&live), [None, Some(7), Some(7), Some(7)]);
        let points = evaluate(&live);
        assert_eq!(points[3].live_arr, Some(517));
        assert!(adjusted_connections("U1", &points).is_some());
    }

    #[test]
    fn a_darwin_forecast_does_not_alter_a_fresh_trust_delay() {
        let mut stops = stops();
        crate::data::journey::apply_delay_estimates(&mut stops, Some(5));
        let darwin = vec![
            None,
            None,
            Some(StopDarwin {
                arrival_forecast: Some(utc(512)),
                departure_forecast: Some(utc(513)),
                ..darwin_stop()
            }),
            Some(StopDarwin {
                arrival_forecast: Some(utc(2)),
                ..darwin_stop()
            }),
        ];
        let live = profile_with_darwin(&stops, &darwin);
        assert_eq!(live.darwin_fill, DarwinFill::default());
        assert_eq!(arr_delays(&live), [None, Some(5), Some(5), Some(5)]);
        // And with no Darwin at all it is the same profile.
        let without = profile_with_darwin(&stops, &[]);
        assert_eq!(arr_delays(&without), arr_delays(&live));
    }

    #[test]
    fn a_darwin_actual_at_a_call_trust_never_reported_beats_the_carried_estimate() {
        // TRUST reported A (5 late) and carries 5 to the rest; Darwin has an
        // actual at B (a call TRUST does not cover): 9 late.
        let mut stops = stops();
        stops[0].actual_departure = Some(utc(485));
        stops[0].last_event_type = Some("DEPARTURE".to_string());
        stops[0].delay_minutes = Some(5);
        crate::data::journey::apply_delay_estimates(&mut stops, Some(5));
        let darwin = vec![
            None,
            Some(StopDarwin {
                arrival_actual: Some(utc(499)),
                ..darwin_stop()
            }),
            None,
            None,
        ];
        let live = profile_with_darwin(&stops, &darwin);
        assert_eq!(
            live.darwin_fill,
            DarwinFill {
                actuals: true,
                forecasts: false
            }
        );
        let points = evaluate(&live);
        assert_eq!(points[1].arr_delay, Some(9));
        // TRUST's carried estimate stays for the calls ahead, but no live
        // time runs backward behind the actual.
        assert_eq!(points[2].arr_delay, Some(5));
        assert!(points[2].live_arr >= points[1].live_dep);
    }

    #[test]
    fn a_darwin_actual_departure_marks_the_call_departed() {
        let darwin = vec![
            Some(StopDarwin {
                departure_actual: Some(utc(483)),
                ..darwin_stop()
            }),
            None,
            None,
            None,
        ];
        let live = profile_with_darwin(&stops(), &darwin);
        let fact = live.fact("A", [None, Some(480)]).expect("fact");
        assert!(fact.departed);
        assert_eq!(fact.dep_delay, Some(3));
    }

    #[test]
    fn a_stale_trust_state_falls_back_to_darwin_for_the_calls_ahead() {
        // TRUST reported A (3 late) but its state is stale: no estimates
        // (`fetch_train_lives` passes no delay), so Darwin's forecast of 8
        // at C is what is known there.
        let mut stops = stops();
        stops[0].actual_departure = Some(utc(483));
        stops[0].last_event_type = Some("DEPARTURE".to_string());
        stops[0].delay_minutes = Some(3);
        let darwin = vec![
            None,
            None,
            Some(StopDarwin {
                arrival_forecast: Some(utc(508)),
                ..darwin_stop()
            }),
            None,
        ];
        let live = profile_with_darwin(&stops, &darwin);
        assert!(live.darwin_fill.forecasts);
        let points = evaluate(&live);
        assert_eq!(points[0].dep_delay, Some(3));
        assert_eq!(points[1].arr_delay, Some(3));
        assert_eq!(points[2].arr_delay, Some(8));
        assert_eq!(points[3].arr_delay, Some(8));
    }

    #[test]
    fn darwin_never_lowers_a_delay_trust_reported_for_a_call() {
        let mut stops = stops();
        stops[1].actual_arrival = Some(utc(496));
        stops[1].last_event_type = Some("ARRIVAL".to_string());
        stops[1].delay_minutes = Some(6);
        let darwin = vec![
            None,
            Some(StopDarwin {
                arrival_actual: Some(utc(492)),
                departure_actual: Some(utc(493)),
                departure_forecast: Some(utc(493)),
                ..darwin_stop()
            }),
            None,
            None,
        ];
        let live = profile_with_darwin(&stops, &darwin);
        assert_eq!(live.darwin_fill, DarwinFill::default());
        let points = evaluate(&live);
        assert_eq!(points[1].arr_delay, Some(6));
        assert!(
            !live
                .fact("B", [Some(490), Some(491)])
                .expect("fact")
                .departed
        );
    }

    fn arr_actuals(live: &TrainLive) -> Vec<bool> {
        evaluate(live).iter().map(|p| p.arr_actual).collect()
    }

    #[test]
    fn a_trust_reported_arrival_is_an_actual_and_the_calls_ahead_are_not() {
        let mut stops = stops();
        stops[1].actual_arrival = Some(utc(496));
        stops[1].last_event_type = Some("ARRIVAL".to_string());
        stops[1].delay_minutes = Some(6);
        crate::data::journey::apply_delay_estimates(&mut stops, Some(6));
        let live = profile(&stops, None, &[]);
        assert_eq!(evaluate(&live)[1].arr_delay, Some(6));
        assert_eq!(arr_actuals(&live), [false, true, false, false]);
    }

    #[test]
    fn a_trust_departure_report_alone_is_not_an_actual_arrival() {
        // TRUST reported only the departure from B: the arrival there is
        // not a reported time, so it stays an estimate.
        let mut stops = stops();
        stops[1].actual_departure = Some(utc(497));
        stops[1].last_event_type = Some("DEPARTURE".to_string());
        stops[1].delay_minutes = Some(6);
        let live = profile(&stops, None, &[]);
        assert_eq!(arr_actuals(&live), [false; 4]);
    }

    #[test]
    fn a_darwin_actual_arrival_is_an_actual() {
        let darwin = vec![
            None,
            Some(StopDarwin {
                arrival_actual: Some(utc(497)),
                ..darwin_stop()
            }),
            None,
            None,
        ];
        let live = profile_with_darwin(&stops(), &darwin);
        assert_eq!(evaluate(&live)[1].arr_delay, Some(7));
        assert_eq!(arr_actuals(&live), [false, true, false, false]);
    }

    #[test]
    fn a_carried_trust_estimate_is_not_an_actual() {
        let mut stops = stops();
        stops[0].actual_departure = Some(utc(485));
        stops[0].last_event_type = Some("DEPARTURE".to_string());
        stops[0].delay_minutes = Some(5);
        crate::data::journey::apply_delay_estimates(&mut stops, Some(5));
        let live = profile(&stops, None, &[]);
        assert_eq!(evaluate(&live)[3].arr_delay, Some(5));
        assert_eq!(arr_actuals(&live), [false; 4]);
    }

    #[test]
    fn a_darwin_forecast_is_not_an_actual() {
        let darwin = vec![
            None,
            Some(StopDarwin {
                arrival_forecast: Some(utc(497)),
                ..darwin_stop()
            }),
            None,
            None,
        ];
        let live = profile_with_darwin(&stops(), &darwin);
        assert_eq!(evaluate(&live)[1].arr_delay, Some(7));
        assert_eq!(arr_actuals(&live), [false; 4]);
    }

    #[test]
    fn an_early_darwin_time_is_no_delay_and_a_missing_scheduled_time_is_ignored() {
        let mut stops = stops();
        stops[1].timetable.working_minute_arrival = None;
        let darwin = vec![
            None,
            Some(StopDarwin {
                arrival_forecast: Some(utc(480)),
                departure_forecast: Some(utc(489)),
                ..darwin_stop()
            }),
            None,
            None,
        ];
        let live = profile_with_darwin(&stops, &darwin);
        let fact = live.fact("B", [None, Some(491)]).expect("fact");
        // Early is clamped to on time; no scheduled arrival to measure
        // against.
        assert_eq!(fact.dep_delay, Some(0));
        assert_eq!(fact.arr_delay, None);
    }

    // --- Calls the Darwin Push Port has cancelled (DS-1004) ---

    /// [`stops`]' Push Port locations (BST: 08:00 is `480`), with the calls
    /// in `cancelled` cancelled.
    fn darwin_with_cancelled(stops: &[JourneyStop], cancelled: &[&str]) -> Vec<Option<StopDarwin>> {
        let off = |tiploc: &str| cancelled.contains(&tiploc);
        crate::data::trip_plan_darwin::resolve(
            stops,
            &crate::data::trip_plan_darwin::test_support::train_calls(&[
                ("A", "", "08:00", off("A")),
                ("B", "08:10", "08:11", off("B")),
                ("C", "08:20", "08:21", off("C")),
                ("D", "08:30", "", off("D")),
            ]),
        )
    }

    /// U1 planned `from` -> `to` on the timetable, then annotated with
    /// `live`: the itinerary's `liveFeasible`, the leg's `live`, and whether
    /// the plan is to be searched again.
    fn annotated_leg(
        (from, to): (&str, &str),
        (dep, arr): (u32, u32),
        live: TrainLive,
    ) -> (Option<bool>, Option<LegLive>, bool) {
        let connections = chain();
        let mut interchange = InterchangeData {
            station_of_crs: HashMap::new(),
            modal_change: schedule_query::ModalChangeBuffer::default(),
            change_time_by_tiploc: HashMap::new(),
            tiploc_to_crs: HashMap::new(),
            crs_to_tiplocs: HashMap::new(),
            fixed_links_from_crs: HashMap::new(),
        };
        for tiploc in ["A", "B", "C", "D"] {
            interchange
                .tiploc_to_crs
                .insert(tiploc.to_string(), tiploc.repeat(3));
            interchange
                .crs_to_tiplocs
                .insert(tiploc.repeat(3), vec![tiploc.to_string()]);
        }
        let mut segments = crate::data::trip_planning_itinerary::plan_via_waypoints(
            &connections,
            &interchange,
            date(),
            &from.repeat(3),
            &[],
            &to.repeat(3),
            NaiveTime::from_hms_opt(7, 50, 0).unwrap(),
            "fastest",
            2,
        )
        .unwrap();
        let chains = chains_for(&connections, &HashSet::from(["U1".to_string()]));
        annotate(
            &mut segments,
            &LiveContext {
                date: date(),
                now: utc(470),
                config: &LiveConfig::default(),
                interchange: &interchange,
                chains: &chains,
                lives: &HashMap::from([("U1".to_string(), live)]),
                snapshot: None,
                overlaid: &HashSet::new(),
                overlaid_read: &HashSet::new(),
                change_extra_minutes: 0,
            },
        );
        let invalidated = plan_invalidated(&segments, &interchange, 0);
        let itinerary = &segments[0].itineraries[0];
        let PlannedLeg::Train {
            live,
            departure_min,
            arrival_min,
            ..
        } = &itinerary.legs[0]
        else {
            panic!("expected a train leg: {:?}", itinerary.legs[0]);
        };
        assert_eq!((*departure_min, *arrival_min), (dep, arr));
        (
            itinerary.live_feasible,
            live.clone().flatten().map(|live| *live),
            invalidated,
        )
    }

    #[test]
    fn alighting_at_a_call_darwin_has_cancelled_is_a_cancelled_leg() {
        let stops = stops();
        let live = profile_with_darwin(&stops, &darwin_with_cancelled(&stops, &["C"]));
        assert_eq!(
            adjusted_connections("U1", &evaluate(&live)),
            Some(vec![
                conn("U1", "A", "B", 480, 490),
                conn("U1", "B", "D", 491, 510)
            ]),
            "the next search runs through C"
        );
        let (feasible, leg, invalidated) = annotated_leg(("A", "C"), (480, 500), live.clone());
        let leg = leg.expect("live data");
        assert!(leg.cancelled);
        assert_eq!(leg.status, "Cancelled");
        assert_eq!((feasible, invalidated), (Some(false), true));
        // Riding through the cancelled call is fine.
        let (feasible, leg, invalidated) = annotated_leg(("A", "D"), (480, 510), live);
        assert!(!leg.expect("live data").cancelled);
        assert_eq!((feasible, invalidated), (Some(true), false));
    }

    /// Darwin leaves the last call a part-cancelled train still makes
    /// uncancelled. Nobody can leave from it: every call they could alight
    /// at is cancelled. Arriving there is fine.
    #[test]
    fn boarding_where_every_later_call_is_cancelled_is_a_cancelled_leg() {
        let stops = stops();
        let live = profile_with_darwin(&stops, &darwin_with_cancelled(&stops, &["C", "D"]));
        assert_eq!(
            adjusted_connections("U1", &evaluate(&live)),
            Some(vec![conn("U1", "A", "B", 480, 490)]),
            "nothing leaves B"
        );
        let (feasible, leg, _) = annotated_leg(("B", "D"), (491, 510), live.clone());
        assert!(leg.expect("live data").cancelled);
        assert_eq!(feasible, Some(false));
        let (feasible, leg, invalidated) = annotated_leg(("A", "B"), (480, 490), live);
        assert!(!leg.expect("live data").cancelled);
        assert_eq!((feasible, invalidated), (Some(true), false));
    }

    #[test]
    fn boarding_at_a_call_darwin_has_cancelled_is_a_cancelled_leg() {
        let stops = stops();
        let live = profile_with_darwin(&stops, &darwin_with_cancelled(&stops, &["B"]));
        let (feasible, leg, _) = annotated_leg(("B", "D"), (491, 510), live);
        assert!(leg.expect("live data").cancelled);
        assert_eq!(feasible, Some(false));
    }

    #[test]
    fn a_call_darwin_does_not_know_or_has_reinstated_is_not_cancelled() {
        let stops = stops();
        for darwin in [vec![None; 4], darwin_with_cancelled(&stops, &[])] {
            let live = profile_with_darwin(&stops, &darwin);
            assert!(!live.has_data());
            assert_eq!(adjusted_connections("U1", &evaluate(&live)), None);
            let (feasible, leg, invalidated) = annotated_leg(("A", "C"), (480, 500), live);
            assert_eq!((feasible, leg, invalidated), (Some(true), None, false));
        }
    }

    #[test]
    fn a_trust_report_at_a_call_outranks_darwins_cancellation() {
        let mut stops = stops();
        stops[2].actual_arrival = Some(utc(503));
        stops[2].last_event_type = Some("ARRIVAL".to_string());
        stops[2].delay_minutes = Some(3);
        let live = profile_with_darwin(&stops, &darwin_with_cancelled(&stops, &["C", "D"]));
        let points = evaluate(&live);
        assert_eq!(points[2].arr_delay, Some(3));
        assert_eq!(
            points.iter().map(|p| p.alights).collect::<Vec<_>>(),
            [true, true, true, false]
        );
    }
}

/// Pins [`service_minute`] and [`service_instant`] around both clock changes
/// of 2025 and 2026. `service_minute` counts the London wall clock, and
/// `service_instant` is `None` for a time that does not exist.
#[cfg(test)]
mod dst_pinning_tests {
    use super::*;

    /// `(date, instant, wall-clock minutes since the date's London midnight)`.
    #[rustfmt::skip]
    const MINUTES: &[(&str, &str, Option<u32>)] = &[
        ("2025-03-29", "2025-03-29T22:00:00Z", Some(1320)),
        ("2025-03-28", "2025-03-29T22:00:00Z", Some(2760)),
        ("2025-03-30", "2025-03-29T22:00:00Z", None),
        ("2025-03-29", "2025-03-29T23:00:00Z", Some(1380)),
        ("2025-03-28", "2025-03-29T23:00:00Z", Some(2820)),
        ("2025-03-30", "2025-03-29T23:00:00Z", None),
        ("2025-03-29", "2025-03-29T23:30:00Z", Some(1410)),
        ("2025-03-28", "2025-03-29T23:30:00Z", Some(2850)),
        ("2025-03-30", "2025-03-29T23:30:00Z", None),
        ("2025-03-30", "2025-03-30T00:00:00Z", Some(0)),
        ("2025-03-29", "2025-03-30T00:00:00Z", Some(1440)),
        ("2025-03-31", "2025-03-30T00:00:00Z", None),
        ("2025-03-30", "2025-03-30T00:30:00Z", Some(30)),
        ("2025-03-29", "2025-03-30T00:30:00Z", Some(1470)),
        ("2025-03-31", "2025-03-30T00:30:00Z", None),
        ("2025-03-30", "2025-03-30T00:59:00Z", Some(59)),
        ("2025-03-29", "2025-03-30T00:59:00Z", Some(1499)),
        ("2025-03-31", "2025-03-30T00:59:00Z", None),
        ("2025-03-30", "2025-03-30T01:00:00Z", Some(120)),
        ("2025-03-29", "2025-03-30T01:00:00Z", Some(1560)),
        ("2025-03-31", "2025-03-30T01:00:00Z", None),
        ("2025-03-30", "2025-03-30T01:01:00Z", Some(121)),
        ("2025-03-29", "2025-03-30T01:01:00Z", Some(1561)),
        ("2025-03-31", "2025-03-30T01:01:00Z", None),
        ("2025-03-30", "2025-03-30T01:30:00Z", Some(150)),
        ("2025-03-29", "2025-03-30T01:30:00Z", Some(1590)),
        ("2025-03-31", "2025-03-30T01:30:00Z", None),
        ("2025-03-30", "2025-03-30T01:59:00Z", Some(179)),
        ("2025-03-29", "2025-03-30T01:59:00Z", Some(1619)),
        ("2025-03-31", "2025-03-30T01:59:00Z", None),
        ("2025-03-30", "2025-03-30T02:00:00Z", Some(180)),
        ("2025-03-29", "2025-03-30T02:00:00Z", Some(1620)),
        ("2025-03-31", "2025-03-30T02:00:00Z", None),
        ("2025-03-30", "2025-03-30T02:30:00Z", Some(210)),
        ("2025-03-29", "2025-03-30T02:30:00Z", Some(1650)),
        ("2025-03-31", "2025-03-30T02:30:00Z", None),
        ("2025-03-30", "2025-03-30T03:00:00Z", Some(240)),
        ("2025-03-29", "2025-03-30T03:00:00Z", Some(1680)),
        ("2025-03-31", "2025-03-30T03:00:00Z", None),
        ("2025-03-30", "2025-03-30T12:00:00Z", Some(780)),
        ("2025-03-29", "2025-03-30T12:00:00Z", Some(2220)),
        ("2025-03-31", "2025-03-30T12:00:00Z", None),
        ("2025-03-30", "2025-03-30T22:59:00Z", Some(1439)),
        ("2025-03-29", "2025-03-30T22:59:00Z", Some(2879)),
        ("2025-03-31", "2025-03-30T22:59:00Z", None),
        ("2025-03-31", "2025-03-30T23:00:00Z", Some(0)),
        ("2025-03-30", "2025-03-30T23:00:00Z", Some(1440)),
        ("2025-04-01", "2025-03-30T23:00:00Z", None),
        ("2025-03-31", "2025-03-30T23:30:00Z", Some(30)),
        ("2025-03-30", "2025-03-30T23:30:00Z", Some(1470)),
        ("2025-04-01", "2025-03-30T23:30:00Z", None),
        ("2025-03-31", "2025-03-31T00:30:00Z", Some(90)),
        ("2025-03-30", "2025-03-31T00:30:00Z", Some(1530)),
        ("2025-04-01", "2025-03-31T00:30:00Z", None),
        ("2025-10-25", "2025-10-25T22:00:00Z", Some(1380)),
        ("2025-10-24", "2025-10-25T22:00:00Z", Some(2820)),
        ("2025-10-26", "2025-10-25T22:00:00Z", None),
        ("2025-10-26", "2025-10-25T23:00:00Z", Some(0)),
        ("2025-10-25", "2025-10-25T23:00:00Z", Some(1440)),
        ("2025-10-27", "2025-10-25T23:00:00Z", None),
        ("2025-10-26", "2025-10-25T23:30:00Z", Some(30)),
        ("2025-10-25", "2025-10-25T23:30:00Z", Some(1470)),
        ("2025-10-27", "2025-10-25T23:30:00Z", None),
        ("2025-10-26", "2025-10-26T00:00:00Z", Some(60)),
        ("2025-10-25", "2025-10-26T00:00:00Z", Some(1500)),
        ("2025-10-27", "2025-10-26T00:00:00Z", None),
        ("2025-10-26", "2025-10-26T00:30:00Z", Some(90)),
        ("2025-10-25", "2025-10-26T00:30:00Z", Some(1530)),
        ("2025-10-27", "2025-10-26T00:30:00Z", None),
        ("2025-10-26", "2025-10-26T00:59:00Z", Some(119)),
        ("2025-10-25", "2025-10-26T00:59:00Z", Some(1559)),
        ("2025-10-27", "2025-10-26T00:59:00Z", None),
        ("2025-10-26", "2025-10-26T01:00:00Z", Some(60)),
        ("2025-10-25", "2025-10-26T01:00:00Z", Some(1500)),
        ("2025-10-27", "2025-10-26T01:00:00Z", None),
        ("2025-10-26", "2025-10-26T01:01:00Z", Some(61)),
        ("2025-10-25", "2025-10-26T01:01:00Z", Some(1501)),
        ("2025-10-27", "2025-10-26T01:01:00Z", None),
        ("2025-10-26", "2025-10-26T01:30:00Z", Some(90)),
        ("2025-10-25", "2025-10-26T01:30:00Z", Some(1530)),
        ("2025-10-27", "2025-10-26T01:30:00Z", None),
        ("2025-10-26", "2025-10-26T01:59:00Z", Some(119)),
        ("2025-10-25", "2025-10-26T01:59:00Z", Some(1559)),
        ("2025-10-27", "2025-10-26T01:59:00Z", None),
        ("2025-10-26", "2025-10-26T02:00:00Z", Some(120)),
        ("2025-10-25", "2025-10-26T02:00:00Z", Some(1560)),
        ("2025-10-27", "2025-10-26T02:00:00Z", None),
        ("2025-10-26", "2025-10-26T02:30:00Z", Some(150)),
        ("2025-10-25", "2025-10-26T02:30:00Z", Some(1590)),
        ("2025-10-27", "2025-10-26T02:30:00Z", None),
        ("2025-10-26", "2025-10-26T03:00:00Z", Some(180)),
        ("2025-10-25", "2025-10-26T03:00:00Z", Some(1620)),
        ("2025-10-27", "2025-10-26T03:00:00Z", None),
        ("2025-10-26", "2025-10-26T12:00:00Z", Some(720)),
        ("2025-10-25", "2025-10-26T12:00:00Z", Some(2160)),
        ("2025-10-27", "2025-10-26T12:00:00Z", None),
        ("2025-10-26", "2025-10-26T22:59:00Z", Some(1379)),
        ("2025-10-25", "2025-10-26T22:59:00Z", Some(2819)),
        ("2025-10-27", "2025-10-26T22:59:00Z", None),
        ("2025-10-26", "2025-10-26T23:00:00Z", Some(1380)),
        ("2025-10-25", "2025-10-26T23:00:00Z", Some(2820)),
        ("2025-10-27", "2025-10-26T23:00:00Z", None),
        ("2025-10-26", "2025-10-26T23:30:00Z", Some(1410)),
        ("2025-10-25", "2025-10-26T23:30:00Z", Some(2850)),
        ("2025-10-27", "2025-10-26T23:30:00Z", None),
        ("2025-10-27", "2025-10-27T00:30:00Z", Some(30)),
        ("2025-10-26", "2025-10-27T00:30:00Z", Some(1470)),
        ("2025-10-28", "2025-10-27T00:30:00Z", None),
        ("2025-12-31", "2025-12-31T22:00:00Z", Some(1320)),
        ("2025-12-30", "2025-12-31T22:00:00Z", Some(2760)),
        ("2026-01-01", "2025-12-31T22:00:00Z", None),
        ("2025-12-31", "2025-12-31T22:59:00Z", Some(1379)),
        ("2025-12-30", "2025-12-31T22:59:00Z", Some(2819)),
        ("2026-01-01", "2025-12-31T22:59:00Z", None),
        ("2025-12-31", "2025-12-31T23:00:00Z", Some(1380)),
        ("2025-12-30", "2025-12-31T23:00:00Z", Some(2820)),
        ("2026-01-01", "2025-12-31T23:00:00Z", None),
        ("2025-12-31", "2025-12-31T23:30:00Z", Some(1410)),
        ("2025-12-30", "2025-12-31T23:30:00Z", Some(2850)),
        ("2026-01-01", "2025-12-31T23:30:00Z", None),
        ("2025-12-31", "2025-12-31T23:59:00Z", Some(1439)),
        ("2025-12-30", "2025-12-31T23:59:00Z", Some(2879)),
        ("2026-01-01", "2025-12-31T23:59:00Z", None),
        ("2026-01-01", "2026-01-01T00:00:00Z", Some(0)),
        ("2025-12-31", "2026-01-01T00:00:00Z", Some(1440)),
        ("2026-01-02", "2026-01-01T00:00:00Z", None),
        ("2026-01-01", "2026-01-01T00:30:00Z", Some(30)),
        ("2025-12-31", "2026-01-01T00:30:00Z", Some(1470)),
        ("2026-01-02", "2026-01-01T00:30:00Z", None),
        ("2026-01-01", "2026-01-01T00:59:00Z", Some(59)),
        ("2025-12-31", "2026-01-01T00:59:00Z", Some(1499)),
        ("2026-01-02", "2026-01-01T00:59:00Z", None),
        ("2026-01-01", "2026-01-01T01:00:00Z", Some(60)),
        ("2025-12-31", "2026-01-01T01:00:00Z", Some(1500)),
        ("2026-01-02", "2026-01-01T01:00:00Z", None),
        ("2026-01-01", "2026-01-01T01:30:00Z", Some(90)),
        ("2025-12-31", "2026-01-01T01:30:00Z", Some(1530)),
        ("2026-01-02", "2026-01-01T01:30:00Z", None),
        ("2026-01-01", "2026-01-01T01:59:00Z", Some(119)),
        ("2025-12-31", "2026-01-01T01:59:00Z", Some(1559)),
        ("2026-01-02", "2026-01-01T01:59:00Z", None),
        ("2026-01-01", "2026-01-01T02:00:00Z", Some(120)),
        ("2025-12-31", "2026-01-01T02:00:00Z", Some(1560)),
        ("2026-01-02", "2026-01-01T02:00:00Z", None),
        ("2026-01-01", "2026-01-01T02:30:00Z", Some(150)),
        ("2025-12-31", "2026-01-01T02:30:00Z", Some(1590)),
        ("2026-01-02", "2026-01-01T02:30:00Z", None),
        ("2026-01-15", "2026-01-15T22:00:00Z", Some(1320)),
        ("2026-01-14", "2026-01-15T22:00:00Z", Some(2760)),
        ("2026-01-16", "2026-01-15T22:00:00Z", None),
        ("2026-01-15", "2026-01-15T22:59:00Z", Some(1379)),
        ("2026-01-14", "2026-01-15T22:59:00Z", Some(2819)),
        ("2026-01-16", "2026-01-15T22:59:00Z", None),
        ("2026-01-15", "2026-01-15T23:00:00Z", Some(1380)),
        ("2026-01-14", "2026-01-15T23:00:00Z", Some(2820)),
        ("2026-01-16", "2026-01-15T23:00:00Z", None),
        ("2026-01-15", "2026-01-15T23:30:00Z", Some(1410)),
        ("2026-01-14", "2026-01-15T23:30:00Z", Some(2850)),
        ("2026-01-16", "2026-01-15T23:30:00Z", None),
        ("2026-01-15", "2026-01-15T23:59:00Z", Some(1439)),
        ("2026-01-14", "2026-01-15T23:59:00Z", Some(2879)),
        ("2026-01-16", "2026-01-15T23:59:00Z", None),
        ("2026-01-16", "2026-01-16T00:00:00Z", Some(0)),
        ("2026-01-15", "2026-01-16T00:00:00Z", Some(1440)),
        ("2026-01-17", "2026-01-16T00:00:00Z", None),
        ("2026-01-16", "2026-01-16T00:30:00Z", Some(30)),
        ("2026-01-15", "2026-01-16T00:30:00Z", Some(1470)),
        ("2026-01-17", "2026-01-16T00:30:00Z", None),
        ("2026-01-16", "2026-01-16T00:59:00Z", Some(59)),
        ("2026-01-15", "2026-01-16T00:59:00Z", Some(1499)),
        ("2026-01-17", "2026-01-16T00:59:00Z", None),
        ("2026-01-16", "2026-01-16T01:00:00Z", Some(60)),
        ("2026-01-15", "2026-01-16T01:00:00Z", Some(1500)),
        ("2026-01-17", "2026-01-16T01:00:00Z", None),
        ("2026-01-16", "2026-01-16T01:30:00Z", Some(90)),
        ("2026-01-15", "2026-01-16T01:30:00Z", Some(1530)),
        ("2026-01-17", "2026-01-16T01:30:00Z", None),
        ("2026-01-16", "2026-01-16T01:59:00Z", Some(119)),
        ("2026-01-15", "2026-01-16T01:59:00Z", Some(1559)),
        ("2026-01-17", "2026-01-16T01:59:00Z", None),
        ("2026-01-16", "2026-01-16T02:00:00Z", Some(120)),
        ("2026-01-15", "2026-01-16T02:00:00Z", Some(1560)),
        ("2026-01-17", "2026-01-16T02:00:00Z", None),
        ("2026-01-16", "2026-01-16T02:30:00Z", Some(150)),
        ("2026-01-15", "2026-01-16T02:30:00Z", Some(1590)),
        ("2026-01-17", "2026-01-16T02:30:00Z", None),
        ("2026-03-28", "2026-03-28T22:00:00Z", Some(1320)),
        ("2026-03-27", "2026-03-28T22:00:00Z", Some(2760)),
        ("2026-03-29", "2026-03-28T22:00:00Z", None),
        ("2026-03-28", "2026-03-28T23:00:00Z", Some(1380)),
        ("2026-03-27", "2026-03-28T23:00:00Z", Some(2820)),
        ("2026-03-29", "2026-03-28T23:00:00Z", None),
        ("2026-03-28", "2026-03-28T23:30:00Z", Some(1410)),
        ("2026-03-27", "2026-03-28T23:30:00Z", Some(2850)),
        ("2026-03-29", "2026-03-28T23:30:00Z", None),
        ("2026-03-29", "2026-03-29T00:00:00Z", Some(0)),
        ("2026-03-28", "2026-03-29T00:00:00Z", Some(1440)),
        ("2026-03-30", "2026-03-29T00:00:00Z", None),
        ("2026-03-29", "2026-03-29T00:30:00Z", Some(30)),
        ("2026-03-28", "2026-03-29T00:30:00Z", Some(1470)),
        ("2026-03-30", "2026-03-29T00:30:00Z", None),
        ("2026-03-29", "2026-03-29T00:59:00Z", Some(59)),
        ("2026-03-28", "2026-03-29T00:59:00Z", Some(1499)),
        ("2026-03-30", "2026-03-29T00:59:00Z", None),
        ("2026-03-29", "2026-03-29T01:00:00Z", Some(120)),
        ("2026-03-28", "2026-03-29T01:00:00Z", Some(1560)),
        ("2026-03-30", "2026-03-29T01:00:00Z", None),
        ("2026-03-29", "2026-03-29T01:01:00Z", Some(121)),
        ("2026-03-28", "2026-03-29T01:01:00Z", Some(1561)),
        ("2026-03-30", "2026-03-29T01:01:00Z", None),
        ("2026-03-29", "2026-03-29T01:30:00Z", Some(150)),
        ("2026-03-28", "2026-03-29T01:30:00Z", Some(1590)),
        ("2026-03-30", "2026-03-29T01:30:00Z", None),
        ("2026-03-29", "2026-03-29T01:59:00Z", Some(179)),
        ("2026-03-28", "2026-03-29T01:59:00Z", Some(1619)),
        ("2026-03-30", "2026-03-29T01:59:00Z", None),
        ("2026-03-29", "2026-03-29T02:00:00Z", Some(180)),
        ("2026-03-28", "2026-03-29T02:00:00Z", Some(1620)),
        ("2026-03-30", "2026-03-29T02:00:00Z", None),
        ("2026-03-29", "2026-03-29T02:30:00Z", Some(210)),
        ("2026-03-28", "2026-03-29T02:30:00Z", Some(1650)),
        ("2026-03-30", "2026-03-29T02:30:00Z", None),
        ("2026-03-29", "2026-03-29T03:00:00Z", Some(240)),
        ("2026-03-28", "2026-03-29T03:00:00Z", Some(1680)),
        ("2026-03-30", "2026-03-29T03:00:00Z", None),
        ("2026-03-29", "2026-03-29T12:00:00Z", Some(780)),
        ("2026-03-28", "2026-03-29T12:00:00Z", Some(2220)),
        ("2026-03-30", "2026-03-29T12:00:00Z", None),
        ("2026-03-29", "2026-03-29T22:59:00Z", Some(1439)),
        ("2026-03-28", "2026-03-29T22:59:00Z", Some(2879)),
        ("2026-03-30", "2026-03-29T22:59:00Z", None),
        ("2026-03-30", "2026-03-29T23:00:00Z", Some(0)),
        ("2026-03-29", "2026-03-29T23:00:00Z", Some(1440)),
        ("2026-03-31", "2026-03-29T23:00:00Z", None),
        ("2026-03-30", "2026-03-29T23:30:00Z", Some(30)),
        ("2026-03-29", "2026-03-29T23:30:00Z", Some(1470)),
        ("2026-03-31", "2026-03-29T23:30:00Z", None),
        ("2026-03-30", "2026-03-30T00:30:00Z", Some(90)),
        ("2026-03-29", "2026-03-30T00:30:00Z", Some(1530)),
        ("2026-03-31", "2026-03-30T00:30:00Z", None),
        ("2026-06-30", "2026-06-30T22:00:00Z", Some(1380)),
        ("2026-06-29", "2026-06-30T22:00:00Z", Some(2820)),
        ("2026-07-01", "2026-06-30T22:00:00Z", None),
        ("2026-06-30", "2026-06-30T22:59:00Z", Some(1439)),
        ("2026-06-29", "2026-06-30T22:59:00Z", Some(2879)),
        ("2026-07-01", "2026-06-30T22:59:00Z", None),
        ("2026-07-01", "2026-06-30T23:00:00Z", Some(0)),
        ("2026-06-30", "2026-06-30T23:00:00Z", Some(1440)),
        ("2026-07-02", "2026-06-30T23:00:00Z", None),
        ("2026-07-01", "2026-06-30T23:30:00Z", Some(30)),
        ("2026-06-30", "2026-06-30T23:30:00Z", Some(1470)),
        ("2026-07-02", "2026-06-30T23:30:00Z", None),
        ("2026-07-01", "2026-06-30T23:59:00Z", Some(59)),
        ("2026-06-30", "2026-06-30T23:59:00Z", Some(1499)),
        ("2026-07-02", "2026-06-30T23:59:00Z", None),
        ("2026-07-01", "2026-07-01T00:00:00Z", Some(60)),
        ("2026-06-30", "2026-07-01T00:00:00Z", Some(1500)),
        ("2026-07-02", "2026-07-01T00:00:00Z", None),
        ("2026-07-01", "2026-07-01T00:30:00Z", Some(90)),
        ("2026-06-30", "2026-07-01T00:30:00Z", Some(1530)),
        ("2026-07-02", "2026-07-01T00:30:00Z", None),
        ("2026-07-01", "2026-07-01T00:59:00Z", Some(119)),
        ("2026-06-30", "2026-07-01T00:59:00Z", Some(1559)),
        ("2026-07-02", "2026-07-01T00:59:00Z", None),
        ("2026-07-01", "2026-07-01T01:00:00Z", Some(120)),
        ("2026-06-30", "2026-07-01T01:00:00Z", Some(1560)),
        ("2026-07-02", "2026-07-01T01:00:00Z", None),
        ("2026-07-01", "2026-07-01T01:30:00Z", Some(150)),
        ("2026-06-30", "2026-07-01T01:30:00Z", Some(1590)),
        ("2026-07-02", "2026-07-01T01:30:00Z", None),
        ("2026-07-01", "2026-07-01T01:59:00Z", Some(179)),
        ("2026-06-30", "2026-07-01T01:59:00Z", Some(1619)),
        ("2026-07-02", "2026-07-01T01:59:00Z", None),
        ("2026-07-01", "2026-07-01T02:00:00Z", Some(180)),
        ("2026-06-30", "2026-07-01T02:00:00Z", Some(1620)),
        ("2026-07-02", "2026-07-01T02:00:00Z", None),
        ("2026-07-01", "2026-07-01T02:30:00Z", Some(210)),
        ("2026-06-30", "2026-07-01T02:30:00Z", Some(1650)),
        ("2026-07-02", "2026-07-01T02:30:00Z", None),
        ("2026-07-15", "2026-07-15T22:00:00Z", Some(1380)),
        ("2026-07-14", "2026-07-15T22:00:00Z", Some(2820)),
        ("2026-07-16", "2026-07-15T22:00:00Z", None),
        ("2026-07-15", "2026-07-15T22:59:00Z", Some(1439)),
        ("2026-07-14", "2026-07-15T22:59:00Z", Some(2879)),
        ("2026-07-16", "2026-07-15T22:59:00Z", None),
        ("2026-07-16", "2026-07-15T23:00:00Z", Some(0)),
        ("2026-07-15", "2026-07-15T23:00:00Z", Some(1440)),
        ("2026-07-17", "2026-07-15T23:00:00Z", None),
        ("2026-07-16", "2026-07-15T23:30:00Z", Some(30)),
        ("2026-07-15", "2026-07-15T23:30:00Z", Some(1470)),
        ("2026-07-17", "2026-07-15T23:30:00Z", None),
        ("2026-07-16", "2026-07-15T23:59:00Z", Some(59)),
        ("2026-07-15", "2026-07-15T23:59:00Z", Some(1499)),
        ("2026-07-17", "2026-07-15T23:59:00Z", None),
        ("2026-07-16", "2026-07-16T00:00:00Z", Some(60)),
        ("2026-07-15", "2026-07-16T00:00:00Z", Some(1500)),
        ("2026-07-17", "2026-07-16T00:00:00Z", None),
        ("2026-07-16", "2026-07-16T00:30:00Z", Some(90)),
        ("2026-07-15", "2026-07-16T00:30:00Z", Some(1530)),
        ("2026-07-17", "2026-07-16T00:30:00Z", None),
        ("2026-07-16", "2026-07-16T00:59:00Z", Some(119)),
        ("2026-07-15", "2026-07-16T00:59:00Z", Some(1559)),
        ("2026-07-17", "2026-07-16T00:59:00Z", None),
        ("2026-07-16", "2026-07-16T01:00:00Z", Some(120)),
        ("2026-07-15", "2026-07-16T01:00:00Z", Some(1560)),
        ("2026-07-17", "2026-07-16T01:00:00Z", None),
        ("2026-07-16", "2026-07-16T01:30:00Z", Some(150)),
        ("2026-07-15", "2026-07-16T01:30:00Z", Some(1590)),
        ("2026-07-17", "2026-07-16T01:30:00Z", None),
        ("2026-07-16", "2026-07-16T01:59:00Z", Some(179)),
        ("2026-07-15", "2026-07-16T01:59:00Z", Some(1619)),
        ("2026-07-17", "2026-07-16T01:59:00Z", None),
        ("2026-07-16", "2026-07-16T02:00:00Z", Some(180)),
        ("2026-07-15", "2026-07-16T02:00:00Z", Some(1620)),
        ("2026-07-17", "2026-07-16T02:00:00Z", None),
        ("2026-07-16", "2026-07-16T02:30:00Z", Some(210)),
        ("2026-07-15", "2026-07-16T02:30:00Z", Some(1650)),
        ("2026-07-17", "2026-07-16T02:30:00Z", None),
        ("2026-10-24", "2026-10-24T22:00:00Z", Some(1380)),
        ("2026-10-23", "2026-10-24T22:00:00Z", Some(2820)),
        ("2026-10-25", "2026-10-24T22:00:00Z", None),
        ("2026-10-25", "2026-10-24T23:00:00Z", Some(0)),
        ("2026-10-24", "2026-10-24T23:00:00Z", Some(1440)),
        ("2026-10-26", "2026-10-24T23:00:00Z", None),
        ("2026-10-25", "2026-10-24T23:30:00Z", Some(30)),
        ("2026-10-24", "2026-10-24T23:30:00Z", Some(1470)),
        ("2026-10-26", "2026-10-24T23:30:00Z", None),
        ("2026-10-25", "2026-10-25T00:00:00Z", Some(60)),
        ("2026-10-24", "2026-10-25T00:00:00Z", Some(1500)),
        ("2026-10-26", "2026-10-25T00:00:00Z", None),
        ("2026-10-25", "2026-10-25T00:30:00Z", Some(90)),
        ("2026-10-24", "2026-10-25T00:30:00Z", Some(1530)),
        ("2026-10-26", "2026-10-25T00:30:00Z", None),
        ("2026-10-25", "2026-10-25T00:59:00Z", Some(119)),
        ("2026-10-24", "2026-10-25T00:59:00Z", Some(1559)),
        ("2026-10-26", "2026-10-25T00:59:00Z", None),
        ("2026-10-25", "2026-10-25T01:00:00Z", Some(60)),
        ("2026-10-24", "2026-10-25T01:00:00Z", Some(1500)),
        ("2026-10-26", "2026-10-25T01:00:00Z", None),
        ("2026-10-25", "2026-10-25T01:01:00Z", Some(61)),
        ("2026-10-24", "2026-10-25T01:01:00Z", Some(1501)),
        ("2026-10-26", "2026-10-25T01:01:00Z", None),
        ("2026-10-25", "2026-10-25T01:30:00Z", Some(90)),
        ("2026-10-24", "2026-10-25T01:30:00Z", Some(1530)),
        ("2026-10-26", "2026-10-25T01:30:00Z", None),
        ("2026-10-25", "2026-10-25T01:59:00Z", Some(119)),
        ("2026-10-24", "2026-10-25T01:59:00Z", Some(1559)),
        ("2026-10-26", "2026-10-25T01:59:00Z", None),
        ("2026-10-25", "2026-10-25T02:00:00Z", Some(120)),
        ("2026-10-24", "2026-10-25T02:00:00Z", Some(1560)),
        ("2026-10-26", "2026-10-25T02:00:00Z", None),
        ("2026-10-25", "2026-10-25T02:30:00Z", Some(150)),
        ("2026-10-24", "2026-10-25T02:30:00Z", Some(1590)),
        ("2026-10-26", "2026-10-25T02:30:00Z", None),
        ("2026-10-25", "2026-10-25T03:00:00Z", Some(180)),
        ("2026-10-24", "2026-10-25T03:00:00Z", Some(1620)),
        ("2026-10-26", "2026-10-25T03:00:00Z", None),
        ("2026-10-25", "2026-10-25T12:00:00Z", Some(720)),
        ("2026-10-24", "2026-10-25T12:00:00Z", Some(2160)),
        ("2026-10-26", "2026-10-25T12:00:00Z", None),
        ("2026-10-25", "2026-10-25T22:59:00Z", Some(1379)),
        ("2026-10-24", "2026-10-25T22:59:00Z", Some(2819)),
        ("2026-10-26", "2026-10-25T22:59:00Z", None),
        ("2026-10-25", "2026-10-25T23:00:00Z", Some(1380)),
        ("2026-10-24", "2026-10-25T23:00:00Z", Some(2820)),
        ("2026-10-26", "2026-10-25T23:00:00Z", None),
        ("2026-10-25", "2026-10-25T23:30:00Z", Some(1410)),
        ("2026-10-24", "2026-10-25T23:30:00Z", Some(2850)),
        ("2026-10-26", "2026-10-25T23:30:00Z", None),
        ("2026-10-26", "2026-10-26T00:30:00Z", Some(30)),
        ("2026-10-25", "2026-10-26T00:30:00Z", Some(1470)),
        ("2026-10-27", "2026-10-26T00:30:00Z", None),
    ];

    /// `(date, minutes past London midnight, instant)`.
    #[rustfmt::skip]
    const INSTANTS: &[(&str, u32, Option<&str>)] = &[
        ("2025-03-30", 0, Some("2025-03-30T00:00:00Z")),
        ("2025-03-29", 1440, Some("2025-03-30T00:00:00Z")),
        ("2025-03-30", 30, Some("2025-03-30T00:30:00Z")),
        ("2025-03-29", 1470, Some("2025-03-30T00:30:00Z")),
        ("2025-03-30", 59, Some("2025-03-30T00:59:00Z")),
        ("2025-03-29", 1499, Some("2025-03-30T00:59:00Z")),
        ("2025-03-30", 60, None),
        ("2025-03-29", 1500, None),
        ("2025-03-30", 61, None),
        ("2025-03-29", 1501, None),
        ("2025-03-30", 90, None),
        ("2025-03-29", 1530, None),
        ("2025-03-30", 119, None),
        ("2025-03-29", 1559, None),
        ("2025-03-30", 120, Some("2025-03-30T01:00:00Z")),
        ("2025-03-29", 1560, Some("2025-03-30T01:00:00Z")),
        ("2025-03-30", 121, Some("2025-03-30T01:01:00Z")),
        ("2025-03-29", 1561, Some("2025-03-30T01:01:00Z")),
        ("2025-03-30", 150, Some("2025-03-30T01:30:00Z")),
        ("2025-03-29", 1590, Some("2025-03-30T01:30:00Z")),
        ("2025-03-30", 180, Some("2025-03-30T02:00:00Z")),
        ("2025-03-29", 1620, Some("2025-03-30T02:00:00Z")),
        ("2025-03-29", 1410, Some("2025-03-29T23:30:00Z")),
        ("2025-03-28", 2850, Some("2025-03-29T23:30:00Z")),
        ("2025-03-29", 1439, Some("2025-03-29T23:59:00Z")),
        ("2025-03-28", 2879, Some("2025-03-29T23:59:00Z")),
        ("2025-10-26", 0, Some("2025-10-25T23:00:00Z")),
        ("2025-10-25", 1440, Some("2025-10-25T23:00:00Z")),
        ("2025-10-26", 30, Some("2025-10-25T23:30:00Z")),
        ("2025-10-25", 1470, Some("2025-10-25T23:30:00Z")),
        ("2025-10-26", 59, Some("2025-10-25T23:59:00Z")),
        ("2025-10-25", 1499, Some("2025-10-25T23:59:00Z")),
        ("2025-10-26", 60, Some("2025-10-26T00:00:00Z")),
        ("2025-10-25", 1500, Some("2025-10-26T00:00:00Z")),
        ("2025-10-26", 61, Some("2025-10-26T00:01:00Z")),
        ("2025-10-25", 1501, Some("2025-10-26T00:01:00Z")),
        ("2025-10-26", 90, Some("2025-10-26T00:30:00Z")),
        ("2025-10-25", 1530, Some("2025-10-26T00:30:00Z")),
        ("2025-10-26", 119, Some("2025-10-26T00:59:00Z")),
        ("2025-10-25", 1559, Some("2025-10-26T00:59:00Z")),
        ("2025-10-26", 120, Some("2025-10-26T02:00:00Z")),
        ("2025-10-25", 1560, Some("2025-10-26T02:00:00Z")),
        ("2025-10-26", 121, Some("2025-10-26T02:01:00Z")),
        ("2025-10-25", 1561, Some("2025-10-26T02:01:00Z")),
        ("2025-10-26", 150, Some("2025-10-26T02:30:00Z")),
        ("2025-10-25", 1590, Some("2025-10-26T02:30:00Z")),
        ("2025-10-26", 180, Some("2025-10-26T03:00:00Z")),
        ("2025-10-25", 1620, Some("2025-10-26T03:00:00Z")),
        ("2025-10-25", 1410, Some("2025-10-25T22:30:00Z")),
        ("2025-10-24", 2850, Some("2025-10-25T22:30:00Z")),
        ("2025-10-25", 1439, Some("2025-10-25T22:59:00Z")),
        ("2025-10-24", 2879, Some("2025-10-25T22:59:00Z")),
        ("2026-03-29", 0, Some("2026-03-29T00:00:00Z")),
        ("2026-03-28", 1440, Some("2026-03-29T00:00:00Z")),
        ("2026-03-29", 30, Some("2026-03-29T00:30:00Z")),
        ("2026-03-28", 1470, Some("2026-03-29T00:30:00Z")),
        ("2026-03-29", 59, Some("2026-03-29T00:59:00Z")),
        ("2026-03-28", 1499, Some("2026-03-29T00:59:00Z")),
        ("2026-03-29", 60, None),
        ("2026-03-28", 1500, None),
        ("2026-03-29", 61, None),
        ("2026-03-28", 1501, None),
        ("2026-03-29", 90, None),
        ("2026-03-28", 1530, None),
        ("2026-03-29", 119, None),
        ("2026-03-28", 1559, None),
        ("2026-03-29", 120, Some("2026-03-29T01:00:00Z")),
        ("2026-03-28", 1560, Some("2026-03-29T01:00:00Z")),
        ("2026-03-29", 121, Some("2026-03-29T01:01:00Z")),
        ("2026-03-28", 1561, Some("2026-03-29T01:01:00Z")),
        ("2026-03-29", 150, Some("2026-03-29T01:30:00Z")),
        ("2026-03-28", 1590, Some("2026-03-29T01:30:00Z")),
        ("2026-03-29", 180, Some("2026-03-29T02:00:00Z")),
        ("2026-03-28", 1620, Some("2026-03-29T02:00:00Z")),
        ("2026-03-28", 1410, Some("2026-03-28T23:30:00Z")),
        ("2026-03-27", 2850, Some("2026-03-28T23:30:00Z")),
        ("2026-03-28", 1439, Some("2026-03-28T23:59:00Z")),
        ("2026-03-27", 2879, Some("2026-03-28T23:59:00Z")),
        ("2026-10-25", 0, Some("2026-10-24T23:00:00Z")),
        ("2026-10-24", 1440, Some("2026-10-24T23:00:00Z")),
        ("2026-10-25", 30, Some("2026-10-24T23:30:00Z")),
        ("2026-10-24", 1470, Some("2026-10-24T23:30:00Z")),
        ("2026-10-25", 59, Some("2026-10-24T23:59:00Z")),
        ("2026-10-24", 1499, Some("2026-10-24T23:59:00Z")),
        ("2026-10-25", 60, Some("2026-10-25T00:00:00Z")),
        ("2026-10-24", 1500, Some("2026-10-25T00:00:00Z")),
        ("2026-10-25", 61, Some("2026-10-25T00:01:00Z")),
        ("2026-10-24", 1501, Some("2026-10-25T00:01:00Z")),
        ("2026-10-25", 90, Some("2026-10-25T00:30:00Z")),
        ("2026-10-24", 1530, Some("2026-10-25T00:30:00Z")),
        ("2026-10-25", 119, Some("2026-10-25T00:59:00Z")),
        ("2026-10-24", 1559, Some("2026-10-25T00:59:00Z")),
        ("2026-10-25", 120, Some("2026-10-25T02:00:00Z")),
        ("2026-10-24", 1560, Some("2026-10-25T02:00:00Z")),
        ("2026-10-25", 121, Some("2026-10-25T02:01:00Z")),
        ("2026-10-24", 1561, Some("2026-10-25T02:01:00Z")),
        ("2026-10-25", 150, Some("2026-10-25T02:30:00Z")),
        ("2026-10-24", 1590, Some("2026-10-25T02:30:00Z")),
        ("2026-10-25", 180, Some("2026-10-25T03:00:00Z")),
        ("2026-10-24", 1620, Some("2026-10-25T03:00:00Z")),
        ("2026-10-24", 1410, Some("2026-10-24T22:30:00Z")),
        ("2026-10-23", 2850, Some("2026-10-24T22:30:00Z")),
        ("2026-10-24", 1439, Some("2026-10-24T22:59:00Z")),
        ("2026-10-23", 2879, Some("2026-10-24T22:59:00Z")),
        ("2026-01-15", 0, Some("2026-01-15T00:00:00Z")),
        ("2026-01-14", 1440, Some("2026-01-15T00:00:00Z")),
        ("2026-01-15", 30, Some("2026-01-15T00:30:00Z")),
        ("2026-01-14", 1470, Some("2026-01-15T00:30:00Z")),
        ("2026-01-15", 90, Some("2026-01-15T01:30:00Z")),
        ("2026-01-14", 1530, Some("2026-01-15T01:30:00Z")),
        ("2026-01-15", 150, Some("2026-01-15T02:30:00Z")),
        ("2026-01-14", 1590, Some("2026-01-15T02:30:00Z")),
        ("2026-01-15", 502, Some("2026-01-15T08:22:00Z")),
        ("2026-01-14", 1942, Some("2026-01-15T08:22:00Z")),
        ("2026-01-15", 1439, Some("2026-01-15T23:59:00Z")),
        ("2026-01-14", 2879, Some("2026-01-15T23:59:00Z")),
        ("2026-07-15", 0, Some("2026-07-14T23:00:00Z")),
        ("2026-07-14", 1440, Some("2026-07-14T23:00:00Z")),
        ("2026-07-15", 30, Some("2026-07-14T23:30:00Z")),
        ("2026-07-14", 1470, Some("2026-07-14T23:30:00Z")),
        ("2026-07-15", 90, Some("2026-07-15T00:30:00Z")),
        ("2026-07-14", 1530, Some("2026-07-15T00:30:00Z")),
        ("2026-07-15", 150, Some("2026-07-15T01:30:00Z")),
        ("2026-07-14", 1590, Some("2026-07-15T01:30:00Z")),
        ("2026-07-15", 502, Some("2026-07-15T07:22:00Z")),
        ("2026-07-14", 1942, Some("2026-07-15T07:22:00Z")),
        ("2026-07-15", 1439, Some("2026-07-15T22:59:00Z")),
        ("2026-07-14", 2879, Some("2026-07-15T22:59:00Z")),
    ];

    #[test]
    fn service_minute_matches_the_table() {
        for &(date, at, expected) in MINUTES {
            assert_eq!(
                service_minute(date.parse().unwrap(), at.parse().unwrap()),
                expected,
                "{at} since {date}"
            );
        }
    }

    #[test]
    fn service_instant_matches_the_table() {
        for &(date, minute, expected) in INSTANTS {
            let expected: Option<DateTime<Utc>> = expected.map(|raw| raw.parse().unwrap());
            assert_eq!(
                service_instant(date.parse().unwrap(), minute),
                expected,
                "{date} + {minute} min"
            );
        }
    }
}

/// The Darwin reads of [`fetch_train_lives_with_darwin`] (DS-591).
#[cfg(test)]
mod darwin_read_tests {
    use super::*;
    use sqlx::postgres::PgPoolOptions;

    fn date() -> NaiveDate {
        NaiveDate::from_ymd_opt(2026, 10, 5).unwrap()
    }

    /// An empty train list reads nothing, Darwin included: the pool here
    /// can never connect, so any query would fail the call.
    #[tokio::test]
    async fn an_empty_train_list_skips_every_read_darwin_included() {
        let pool = PgPoolOptions::new()
            .connect_lazy("postgres://nobody@127.0.0.1:1/none")
            .unwrap();
        let config = LiveConfig::default();
        let now = Utc::now();
        let lives = fetch_train_lives_with_darwin(&pool, date(), &[], &config, now)
            .await
            .unwrap();
        assert!(lives.is_empty());
        let calls = crate::data::trip_plan_darwin::fetch_calls(&pool, date(), &[])
            .await
            .unwrap();
        assert!(calls.is_empty());
    }

    async fn connect() -> PgPool {
        let url = std::env::var("DATABASE_URL").expect("DATABASE_URL must be set");
        PgPoolOptions::new()
            .connect(&url)
            .await
            .expect("connect to postgres")
    }

    async fn cleanup(pool: &PgPool) {
        for sql in [
            "DELETE FROM darwin_calls WHERE rid = 'TDW-TDWMID1'",
            "DELETE FROM darwin_services WHERE rid = 'TDW-TDWMID1'",
            "DELETE FROM schedule_calling_points_full WHERE uid = 'TDWMID1'",
        ] {
            sqlx::query(sql).execute(pool).await.expect("cleanup");
        }
    }

    /// A train booked 23:50 to 00:10 (the next day), which only Darwin knows,
    /// forecasting the arrival at `arrival_et_b`.
    async fn seed(pool: &PgPool, arrival_et_b: Option<&str>) {
        let uid = "TDWMID1";
        let rid = "TDW-TDWMID1";
        let ts: DateTime<Utc> = "2026-10-05T20:00:00Z".parse().unwrap();
        sqlx::query(
            "INSERT INTO schedule_calling_points_full \
             (service_date, uid, seq, tiploc, kind, booked_arrival, booked_departure, day_offset) \
             VALUES ($1, $2, 0, 'TDWMA', 'origin', NULL, '23:50', 0), \
                    ($1, $2, 1, 'TDWMB', 'terminate', '00:10', NULL, 1)",
        )
        .bind(date())
        .bind(uid)
        .execute(pool)
        .await
        .expect("seed schedule");
        sqlx::query(
            "INSERT INTO darwin_services (rid, uid, ssd, toc, is_passenger, is_deleted, \
                                          schedule_ts, message_ts) \
             VALUES ($1, $2, $3, 'LS', TRUE, FALSE, $4, $4)",
        )
        .bind(rid)
        .bind(uid)
        .bind(date())
        .bind(ts)
        .execute(pool)
        .await
        .expect("seed darwin_services");
        for (tiploc, wta, wtd, arrival_et) in [
            ("TDWMA", "", "23:50", None),
            ("TDWMB", "00:10", "", arrival_et_b),
        ] {
            sqlx::query(
                "INSERT INTO darwin_calls (rid, tiploc, wta, wtd, wtp, ssd, arrival_et, \
                                           schedule_ts, ts_ts) \
                 VALUES ($1, $2, $3, $4, '', $5, $6, $7, $7)",
            )
            .bind(rid)
            .bind(tiploc)
            .bind(wta)
            .bind(wtd)
            .bind(date())
            .bind(arrival_et)
            .bind(ts)
            .execute(pool)
            .await
            .expect("seed darwin_calls");
        }
    }

    /// A train booked 23:50 to 00:10 (the next day) with Darwin forecasting
    /// the arrival at "00:25": 15 late, not 23 hours and 45 minutes early,
    /// and the same arrival at "23:58" (the evening before the booked
    /// 00:10) is early, so no delay.
    #[tokio::test]
    #[ignore = "requires a live database; run with `cargo test -p api \
                data::trip_plan_live -- --ignored --test-threads=1`"]
    async fn a_darwin_forecast_across_midnight_is_dated_by_the_service_day() {
        let pool = connect().await;
        let uid = "TDWMID1";
        let connections = [Connection {
            operator: schedule_query::OperatorId::UNKNOWN,
            uid: uid.to_string().into(),
            from_tiploc: "TDWMA".to_string().into(),
            to_tiploc: "TDWMB".to_string().into(),
            departure_min: 1430,
            arrival_min: 1450,
            working_departure_min: 1430,
            working_arrival_min: 1450,
            can_board: true,
            can_alight: true,
        }];
        let chain: Vec<&Connection> = connections.iter().collect();

        for (forecast, delay) in [("00:25", 15), ("23:58", 0)] {
            cleanup(&pool).await;
            seed(&pool, Some(forecast)).await;

            let config = LiveConfig::default();
            let now: DateTime<Utc> = "2026-10-05T21:00:00Z".parse().unwrap();
            let uids = [uid.to_string()];
            let lives = fetch_train_lives_with_darwin(&pool, date(), &uids, &config, now)
                .await
                .unwrap();
            let live = lives.get(uid).expect("a profile from Darwin alone");
            let points = evaluate_chain(&chain, live);
            assert_eq!(points[1].arr_delay, Some(delay), "forecast {forecast}");
            assert_eq!(
                points[1].live_arr,
                Some(1450 + u32::try_from(delay).unwrap()),
                "forecast {forecast}"
            );
            // Without Darwin the same train has no profile at all.
            let plain = fetch_train_lives(&pool, date(), &uids, &config, now)
                .await
                .unwrap();
            assert!(plain.is_empty(), "{plain:?}");
        }
        cleanup(&pool).await;
    }

    /// The same overnight train, its call after midnight cancelled by Darwin,
    /// then reinstated: only `/Trips/plan`'s read stops serving it, and only
    /// while it is cancelled.
    #[tokio::test]
    #[ignore = "requires a live database; run with `cargo test -p api \
                data::trip_plan_live -- --ignored --test-threads=1`"]
    async fn a_call_after_midnight_darwin_cancels_is_not_served_until_reinstated() {
        let pool = connect().await;
        let uid = "TDWMID1";
        let connections = [Connection {
            operator: schedule_query::OperatorId::UNKNOWN,
            uid: uid.to_string().into(),
            from_tiploc: "TDWMA".to_string().into(),
            to_tiploc: "TDWMB".to_string().into(),
            departure_min: 1430,
            arrival_min: 1450,
            working_departure_min: 1430,
            working_arrival_min: 1450,
            can_board: true,
            can_alight: true,
        }];
        let chain: Vec<&Connection> = connections.iter().collect();
        let config = LiveConfig::default();
        let now: DateTime<Utc> = "2026-10-05T21:00:00Z".parse().unwrap();
        let uids = [uid.to_string()];

        cleanup(&pool).await;
        seed(&pool, None).await;
        for cancelled in [true, false] {
            sqlx::query(
                "UPDATE darwin_calls SET is_cancelled = $1 \
                 WHERE rid = 'TDW-TDWMID1' AND tiploc = 'TDWMB'",
            )
            .bind(cancelled)
            .execute(&pool)
            .await
            .expect("set is_cancelled");
            let plan = fetch_train_lives_for_plan(&pool, date(), &uids, &config, now)
                .await
                .unwrap();
            if cancelled {
                let live = plan.get(uid).expect("a profile from Darwin alone");
                let served: Vec<bool> = evaluate_chain(&chain, live)
                    .iter()
                    .map(|p| p.alights)
                    .collect();
                assert_eq!(served, [true, false]);
            } else {
                assert!(plan.is_empty(), "nothing known: {plan:?}");
            }
            // Journey feasibility's read takes no cancellation from Darwin.
            let journeys = fetch_train_lives_with_darwin(&pool, date(), &uids, &config, now)
                .await
                .unwrap();
            assert!(journeys.is_empty(), "{journeys:?}");
        }
        cleanup(&pool).await;
    }
}
