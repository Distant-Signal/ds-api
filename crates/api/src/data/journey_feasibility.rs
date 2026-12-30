//! Whether each change in a saved journey still works, on live times and
//! with the station's minimum change time (spec
//! docs/superpowers/specs/2026-10-22-mid-journey-changes-design.md §5.1,
//! Phase 0). Served on `GET /Journeys/{id}` as each leg's `connection`.
//!
//! Built on the `/Trips/plan` live overlay's own layers
//! ([`trip_plan_live`]), so a planned itinerary and a saved journey are
//! judged by one rule:
//!
//! 1. each train leg's calls become a connection chain, and
//!    [`trip_plan_live::evaluate_chain`] applies the train's
//!    [`trip_plan_live::TrainLive`] (read with
//!    [`trip_plan_live::fetch_train_lives`] inside the live window, or with
//!    `JOURNEY_TIGHT_CONNECTIONS` [`trip_plan_live::fetch_train_lives_with_darwin`],
//!    which adds the Darwin Push Port's times where TRUST has nothing; else
//!    the timetable alone): which calls still happen, and when;
//! 2. [`evaluate_connections`] (pure) walks the legs in order and judges
//!    each change with [`trip_plan_live::interchange_feasible`], charging
//!    the minimum change time (`schedule_query::minimum_change_time`, MSN)
//!    at the boarding station, or a fixed link (read both ways) plus that
//!    MSN when the change is between two stations.
//!
//! Every minute here follows one rounding rule, [`floor_minute`]: instants
//! are floored to the whole minute before they are compared or subtracted.

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, LazyLock};

use chrono::{DateTime, NaiveDate, Timelike, Utc};
use schedule_query::{ChangeTime, Connection, InterchangeData, normalize_tiploc};
use serde::Serialize;
use sqlx::PgPool;

use crate::data::journey::JourneyStop;
use crate::data::leg_visit::{self, BoardingHint};
use crate::data::trip_plan_live::{self, LiveConfig, TrainLive};
use crate::data::trip_planning::{self, GraphCache};

/// A change with less spare time than this, after the minimum change time,
/// is at risk once delays have eaten into it (spec §5.1).
pub const AT_RISK_SLACK_MINUTES: i64 = 3;

/// Hysteresis (DS-638, tight rules only): a change already judged missed
/// (a `connection_missed` break holds it, see [`JourneyTimings::hold_missed`])
/// counts as working again only once it has at least this many minutes to
/// spare after what it needs. At exactly the minimum it stays missed, so a
/// one minute wobble of a live estimate (a Darwin or TRUST update) around
/// the minimum neither ends the break nor, coming back, opens a new one
/// (and pushes again): the state changes only after a move of two minutes.
pub const RECOVERY_MARGIN_MINUTES: i64 = 1;

/// The env switch for the tight-connection rules ([`ConnectionRules`]).
pub const TIGHT_CONNECTIONS_ENV: &str = "JOURNEY_TIGHT_CONNECTIONS";

/// Rules that change how a saved journey's changes are judged, each off by
/// default: with every one off, the judgement is exactly the earlier one.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ConnectionRules {
    /// `JOURNEY_TIGHT_CONNECTIONS` (default false), DS-638:
    ///
    /// - a change below the time it needs, onto a train that has not left
    ///   (no actual departure from the boarding stop, in TRUST or the Push
    ///   Port) and is not cancelled, is [`ConnectionState::Tight`], not
    ///   `missed`: it is `missed` only once that train has gone. The break
    ///   logic then opens no `connection_missed` break for it;
    /// - after a walk between two trains (a leg with transit mode `walk`),
    ///   the time the change needs is the larger of that walk and the
    ///   station's minimum change time, not both: the minutes still owed
    ///   after the walk are the minimum change time less the walk's own.
    pub tight: bool,
    /// The traveller's own extra minutes to change trains (DS-757,
    /// `users.change_extra_minutes`, 0..=30; default 0): added to every
    /// change that needs time, so the time a change needs is the station's
    /// minimum change time (after a walk, what is left of it) plus this; a
    /// fixed link's minutes plus both. Staying on one train stays free, and
    /// a station that allows no interchange is still not judged. It moves
    /// only what a change needs, never when a train has gone: `missed` still
    /// means the onward train has left or is cancelled. Honoured only with
    /// [`Self::tight`] (a larger requirement under the old rule would read as
    /// `missed` while the train is still there); [`journey_timings`] zeroes
    /// it otherwise. Never in [`Self::from_env`]: it is per user.
    pub extra_change_minutes: u32,
}

impl ConnectionRules {
    /// Reads [`TIGHT_CONNECTIONS_ENV`] (an unreadable value is the
    /// default, off).
    pub fn from_env() -> Self {
        Self {
            tight: trip_plan_live::env_bool(TIGHT_CONNECTIONS_ENV, false),
            extra_change_minutes: 0,
        }
    }

    /// These rules with the traveller's `extra` minutes, or none when
    /// [`Self::tight`] is off (see [`Self::extra_change_minutes`]).
    #[must_use]
    pub fn with_extra(self, extra: u32) -> Self {
        Self {
            extra_change_minutes: if self.tight { extra } else { 0 },
            ..self
        }
    }
}

static CONNECTION_RULES: LazyLock<ConnectionRules> = LazyLock::new(ConnectionRules::from_env);

/// The rules this process runs with.
pub fn connection_rules() -> ConnectionRules {
    #[cfg(test)]
    if let Some(pinned) = PINNED_RULES.with(std::cell::Cell::get) {
        return pinned;
    }
    *CONNECTION_RULES
}

#[cfg(test)]
thread_local! {
    static PINNED_RULES: std::cell::Cell<Option<ConnectionRules>> =
        const { std::cell::Cell::new(None) };
}

/// Pins [`connection_rules`] to `rules` on the current thread until the
/// guard is dropped, so a db test needs no environment variable (the
/// process-wide value is read once). Like
/// `routes::pin_london_now_for_tests`, it holds for a current-thread
/// runtime only.
#[cfg(test)]
#[must_use = "the pin is lifted as soon as the guard is dropped"]
pub(crate) fn pin_rules_for_tests(rules: ConnectionRules) -> PinnedRules {
    PINNED_RULES.with(|cell| cell.set(Some(rules)));
    PinnedRules(())
}

/// Guard returned by [`pin_rules_for_tests`].
#[cfg(test)]
pub(crate) struct PinnedRules(());

#[cfg(test)]
impl Drop for PinnedRules {
    fn drop(&mut self) {
        PINNED_RULES.with(|cell| cell.set(None));
    }
}

/// How one change between two consecutive legs stands.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, ts_rs::TS)]
#[serde(rename_all = "camelCase")]
pub enum ConnectionState {
    /// Enough time to change, with room to spare (or none was needed).
    Ok,
    /// Delays leave less than [`AT_RISK_SLACK_MINUTES`] to spare, or the
    /// change was booked below the minimum change time and is no worse.
    AtRisk,
    /// Only with `JOURNEY_TIGHT_CONNECTIONS` (additive, DS-638): the
    /// traveller is not expected to get to the next train before it leaves,
    /// but it has not left yet (and is not cancelled), so the change may
    /// still work: the gap is under the time the change needs, whatever the
    /// slack, even a negative estimated one. Not a break, no push. Becomes
    /// `missed` once the train has departed.
    Tight,
    /// The next leg leaves before the traveller can get to it (with
    /// `JOURNEY_TIGHT_CONNECTIONS`: and has left).
    Missed,
    /// Not judged: a time is unknown, a train is cancelled at either end of
    /// the change, the station allows no interchange (MSN 98 or 99), or no
    /// fixed link joins two different stations.
    Unknown,
}

/// Declared as an extensible enum (`x-extensible-enum`, not a `oneOf` of
/// constants): `tight` was added after the other four, and the `OpenAPI`
/// breaking-change check rejects a new value in a closed one. A client
/// treats a value it does not know as `atRisk`.
impl schemars::JsonSchema for ConnectionState {
    fn schema_name() -> std::borrow::Cow<'static, str> {
        "ConnectionState".into()
    }

    fn json_schema(_: &mut schemars::SchemaGenerator) -> schemars::Schema {
        schemars::json_schema!({
            "type": "string",
            "description": "How one change between two consecutive legs stands. The set may \
                gain values: treat an unknown one as `atRisk`. `ok`: enough time to change, \
                with room to spare (or none was needed). `atRisk`: delays leave less than \
                3 minutes to spare, or the change was booked below the minimum change time \
                and is no worse. `tight` (only with JOURNEY_TIGHT_CONNECTIONS): the traveller \
                is not expected to get to the next train before it leaves, but it has not \
                left yet and is not cancelled, so the change may still work; not a break. \
                `missed`: the next leg leaves before the traveller can get to it (with \
                JOURNEY_TIGHT_CONNECTIONS: and has left). `unknown`: not judged: a time is \
                unknown, a train is cancelled at either end of the change, the station \
                allows no interchange (MSN 98 or 99), or no fixed link joins two different \
                stations.",
            "x-extensible-enum": ["ok", "atRisk", "tight", "missed", "unknown"]
        })
    }
}

/// The change onto a leg from the one before it (`connection` on every
/// leg of `GET /Journeys/{id}` after the first).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, ts_rs::TS, schemars::JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct LegConnection {
    /// Minutes from the previous leg's expected arrival (reported, else
    /// estimated, else timetabled) to this leg's expected departure.
    /// Negative when this leg leaves first. `null` when either is unknown.
    pub gap_minutes: Option<i64>,
    /// The time the change needs: the boarding station's minimum change
    /// time, a fixed link's minutes plus that, or 0 staying on one train;
    /// for the journey's owner reading with their session, plus their own
    /// extra change minutes (`extraMinutes`).
    /// `null` when not known (see [`ConnectionState::Unknown`]) or when the
    /// next leg is untracked (a walk or a Tube ride starts when you do).
    pub minimum_change_minutes: Option<u32>,
    pub state: ConnectionState,
    /// Set when the change works only because the next train is running
    /// late (additive, DS-141; absent otherwise): it would not, on the
    /// next train's timetabled departure. The state is judged as before
    /// (usually `ok`); this says the train could leave earlier than
    /// expected. See [`trip_plan_live::LateDepartureReliance`].
    #[serde(skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub relies_on_late_departure: Option<trip_plan_live::LateDepartureReliance<DateTime<Utc>>>,
    /// Onto a timetabled leg (DS-237, additive; absent otherwise): the
    /// ride its timetable has first from when the traveller gets there,
    /// when that is not the planned one (the traveller arrives late, or
    /// the timetable has moved it). The changes after it are judged from
    /// its arrival. Scheduled times, never live.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub next_timetabled: Option<TimetabledRide>,
    /// The traveller's own extra minutes to change trains that are in
    /// `minimumChangeMinutes` (additive, DS-757; `PUT
    /// /preferences/change-time`), so a client can say "needs M, including E
    /// extra". Absent when there is none, on a change that needs no time,
    /// and on every read but the journey owner's own session read (a group
    /// member, a share link and a delegated caller get neither it nor the
    /// extra in `minimumChangeMinutes`). Absent too with
    /// `JOURNEY_TIGHT_CONNECTIONS` off, when it is not applied.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub extra_minutes: Option<u32>,
}

impl LegConnection {
    /// Minutes to spare after what the change needs (`gapMinutes` less
    /// `minimumChangeMinutes`), when both are known; negative when short.
    pub fn slack_minutes(&self) -> Option<i64> {
        Some(self.gap_minutes? - i64::from(self.minimum_change_minutes?))
    }
}

/// A ride of a timetabled leg, by its scheduled times.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, ts_rs::TS, schemars::JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct TimetabledRide {
    pub departure: DateTime<Utc>,
    pub arrival: DateTime<Utc>,
}

/// One train leg's boarding and alighting calls, timetabled and live.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TrainLegTiming {
    pub uid: String,
    pub date: NaiveDate,
    pub board_crs: String,
    pub board_tiploc: String,
    pub alight_crs: String,
    pub sched_dep: DateTime<Utc>,
    pub live_dep: DateTime<Utc>,
    pub sched_arr: DateTime<Utc>,
    pub live_arr: DateTime<Utc>,
    /// The train still calls at both ends of the leg.
    pub served: bool,
    /// The train has left the boarding stop: an actual departure, from
    /// TRUST or the Push Port (never an estimate).
    pub departed: bool,
}

/// One leg as [`evaluate_connections`] sees it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LegTiming {
    Train(TrainLegTiming),
    /// A Tube ride, bus or walk: its planned times. A timetabled leg
    /// (DS-237) also has its line's rides between its two stops around
    /// then, in departure order (else empty): the traveller takes the
    /// first one leaving once they get there.
    Untracked {
        departure: Option<DateTime<Utc>>,
        arrival: Option<DateTime<Utc>>,
        rides: Vec<TimetabledRide>,
        /// The leg's transit mode is `walk`.
        walk: bool,
    },
    /// A train leg with no train picked yet, or whose calls aren't known.
    Unknown,
}

/// Where and when the traveller is ready to start the next leg.
struct Ready {
    at: DateTime<Utc>,
    /// The same on the timetable (for the slack the plan was booked with).
    sched_at: DateTime<Utc>,
    /// The station, or `None` after an untracked leg (a place).
    crs: Option<String>,
    /// The train ridden there, to tell staying aboard from a change.
    train: Option<(String, NaiveDate)>,
    served: bool,
    /// Minutes of the walk that brought the traveller here (the planned
    /// length of a `walk` leg just before), else 0.
    walk_minutes: u32,
}

/// The planned minutes of `leg`, when it is a plain walk (no timetable).
pub fn walk_minutes(leg: &LegTiming) -> u32 {
    match leg {
        LegTiming::Untracked {
            departure: Some(departure),
            arrival: Some(arrival),
            rides,
            walk: true,
        } if rides.is_empty() => u32::try_from(whole_minutes(*departure, *arrival)).unwrap_or(0),
        _ => 0,
    }
}

/// The whole minute `at` falls in, in minutes since the Unix epoch: the
/// seconds are dropped (floored, toward the past).
///
/// The one rounding rule of a journey's judgement (DS-638): every instant
/// is floored to its whole minute before it is compared or subtracted, so
/// every gap, slack, walk and delay in minutes is a difference of two whole
/// minutes, exact, never a duration truncated toward zero (which rounds a
/// negative gap up). It is the rule the live overlay already follows: a
/// call's delay is `floor(observed - scheduled)` against a whole-minute
/// public time (`trip_plan_live::delay_between`, so a 7.5 minute delay is
/// 7), and service minutes are floored (`trip_plan_live::service_minute`),
/// the minutes the trip planner works in. London's offset from UTC is whole
/// hours, so flooring in UTC is flooring on London's clock.
pub fn floor_minute(at: DateTime<Utc>) -> i64 {
    at.timestamp().div_euclid(60)
}

/// Whole minutes from `from` to `to` by [`floor_minute`] (negative when
/// `to` is earlier).
pub fn whole_minutes(from: DateTime<Utc>, to: DateTime<Utc>) -> i64 {
    floor_minute(to) - floor_minute(from)
}

/// The state of a change with `gap` minutes available, `planned_gap` on
/// the timetable, needing `required`. `onward_gone`: the train it changes
/// onto has left or is cancelled; it matters only to
/// [`ConnectionRules::tight`], which keeps a change that cannot be made
/// [`ConnectionState::Tight`] until then.
fn classify(
    gap: i64,
    planned_gap: i64,
    required: u32,
    rules: ConnectionRules,
    onward_gone: bool,
) -> ConnectionState {
    let slack = gap - i64::from(required);
    let planned_slack = planned_gap - i64::from(required);
    if rules.tight {
        if gap < 0 || !trip_plan_live::interchange_feasible(gap, 0, required) {
            return if onward_gone {
                ConnectionState::Missed
            } else if gap >= 0 && planned_slack < 0 && slack >= planned_slack {
                // Booked below the minimum and no worse than booked.
                ConnectionState::AtRisk
            } else {
                ConnectionState::Tight
            };
        }
    } else {
        if gap < 0 {
            return ConnectionState::Missed;
        }
        if !trip_plan_live::interchange_feasible(gap, 0, required) {
            // Booked below the minimum and no worse than booked: tight, as it
            // always was. Otherwise delays have broken it.
            return if planned_slack < 0 && slack >= planned_slack {
                ConnectionState::AtRisk
            } else {
                ConnectionState::Missed
            };
        }
    }
    if slack < AT_RISK_SLACK_MINUTES && slack < planned_slack {
        ConnectionState::AtRisk
    } else {
        ConnectionState::Ok
    }
}

/// The traveller's extra minutes in a change needing `required`: none under
/// the old rule, none for 0 owed (staying aboard), as a change that needs
/// time always holds at least the extra.
fn extra_in(rules: ConnectionRules, required: u32) -> Option<u32> {
    (rules.tight && rules.extra_change_minutes > 0 && required >= rules.extra_change_minutes)
        .then_some(rules.extra_change_minutes)
}

/// The MSN at `tiploc`, `None` for no interchange (98/99).
fn msn(interchange: &InterchangeData, tiploc: &str) -> Option<u32> {
    match schedule_query::minimum_change_time(interchange, tiploc) {
        ChangeTime::Finite(minutes) => Some(minutes),
        ChangeTime::NoInterchange => None,
    }
}

/// The minutes a change from `ready` onto `next` needs, `None` when it
/// can't be judged.
fn required_change(
    ready: &Ready,
    next: &TrainLegTiming,
    interchange: &InterchangeData,
    rules: ConnectionRules,
) -> Option<u32> {
    // One station: the same CRS, or (with `TRIP_PLAN_STATION_GROUPS` on,
    // when the interchange data carries the groups) two members of one
    // station group, which the planner changes between at the boarded
    // TIPLOC's change time. A train is the same only at the same CRS.
    let same_station = ready.crs.as_deref().is_some_and(|crs| {
        crs.eq_ignore_ascii_case(&next.board_crs)
            || trip_planning::same_station_group(interchange, crs, &next.board_crs)
    });
    if same_station && ready.train.as_ref() == Some(&(next.uid.clone(), next.date)) {
        // Staying on the same train.
        return Some(0);
    }
    // The traveller's own extra, only under the tight rules (see
    // `ConnectionRules::extra_change_minutes`).
    let extra = if rules.tight {
        rules.extra_change_minutes
    } else {
        0
    };
    match ready.crs.as_deref() {
        // Walked or rode in from a place: the station's MSN to reach the
        // platform, as the planners charge it at every fresh boarding.
        None => {
            let msn = msn(interchange, &next.board_tiploc)?;
            // A walk before the change is the change's own first minutes
            // (DS-638): the larger of the two, not both.
            Some(if rules.tight {
                msn.saturating_sub(ready.walk_minutes) + extra
            } else {
                msn
            })
        }
        Some(_) if same_station => Some(msn(interchange, &next.board_tiploc)? + extra),
        Some(from_crs) => {
            let local = common::zone::london_local(ready.at);
            // Both codes are upper case (`train_leg_timing`).
            let link = schedule_query::fixed_link_between(
                interchange,
                from_crs,
                &next.board_crs,
                local.date_naive().into(),
                local.hour() * 60 + local.minute(),
            )?;
            let link_minutes = u32::try_from(link.minutes.max(0)).unwrap_or(0);
            Some(link_minutes + msn(interchange, &next.board_tiploc).unwrap_or(0) + extra)
        }
    }
}

/// The change from `ready` onto `next`, needing `required` minutes, works
/// only because `next` is running late ([`trip_plan_live::late_departure_slack`],
/// the planner's rule). Never for staying aboard one train.
fn late_departure_reliance(
    ready: &Ready,
    next: &TrainLegTiming,
    required: u32,
) -> Option<trip_plan_live::LateDepartureReliance<DateTime<Utc>>> {
    let same_train = ready.train.as_ref() == Some(&(next.uid.clone(), next.date));
    if same_train {
        return None;
    }
    let slack = trip_plan_live::late_departure_slack(
        whole_minutes(ready.at, next.sched_dep),
        whole_minutes(ready.at, next.live_dep),
        0,
        required,
    )?;
    Some(trip_plan_live::LateDepartureReliance {
        scheduled_departure: next.sched_dep,
        expected_departure: next.live_dep,
        delay_minutes: whole_minutes(next.sched_dep, next.live_dep),
        slack_if_on_time_minutes: slack,
    })
}

/// The ride of a timetabled leg the traveller takes when ready at
/// `ready` (`None`: at the start of the journey): the first leaving at or
/// after the later of then and the planned departure. `None` with no
/// rides, or none that late (the leg then shifts as any untracked leg).
fn ride_taken(
    rides: &[TimetabledRide],
    departure: DateTime<Utc>,
    ready: Option<DateTime<Utc>>,
) -> Option<TimetabledRide> {
    let from = ready.map_or(departure, |at| at.max(departure));
    rides.iter().find(|ride| ride.departure >= from).copied()
}

/// Every leg's [`LegConnection`] (`None` for the first), in order. Pure.
///
/// An untracked leg is never missed: it starts when the traveller gets
/// there, keeping its planned duration, and the change after it is judged
/// from that shifted arrival (spec §5.1). A timetabled one (DS-237) is
/// re-timed instead: the traveller takes its line's first ride leaving
/// once they are there, and the change after it is judged from that
/// ride's arrival. A change involving a leg with unknown times, or a train
/// cancelled at either end, is [`ConnectionState::Unknown`]; the
/// cancellation shows on the leg itself.
pub fn evaluate_connections(
    legs: &[LegTiming],
    interchange: &InterchangeData,
    rules: ConnectionRules,
) -> Vec<Option<LegConnection>> {
    evaluate(legs, interchange, rules).0
}

/// [`evaluate_connections`], and when the traveller is ready after each
/// leg (`None` where unknown): a train's live arrival, an untracked leg's
/// shifted or re-timed arrival.
fn evaluate(
    legs: &[LegTiming],
    interchange: &InterchangeData,
    rules: ConnectionRules,
) -> (Vec<Option<LegConnection>>, Vec<Option<DateTime<Utc>>>) {
    let unknown = |gap_minutes: Option<i64>| LegConnection {
        gap_minutes,
        minimum_change_minutes: None,
        state: ConnectionState::Unknown,
        relies_on_late_departure: None,
        next_timetabled: None,
        extra_minutes: None,
    };
    let mut out = Vec::with_capacity(legs.len());
    let mut ready_after = Vec::with_capacity(legs.len());
    let mut ready: Option<Ready> = None;
    for (index, leg) in legs.iter().enumerate() {
        let connection = match (index, &ready, leg) {
            (0, _, _) => None,
            (_, _, LegTiming::Unknown) | (_, None, _) => Some(unknown(None)),
            (
                _,
                Some(r),
                LegTiming::Untracked {
                    departure,
                    arrival,
                    rides,
                    ..
                },
            ) => {
                let taken = departure.and_then(|d| ride_taken(rides, d, Some(r.at)));
                let boards = taken.map(|ride| ride.departure).or(*departure);
                let gap = boards.map(|d| whole_minutes(r.at, d));
                Some(match gap {
                    Some(gap) => LegConnection {
                        gap_minutes: Some(gap),
                        minimum_change_minutes: None,
                        state: ConnectionState::Ok,
                        relies_on_late_departure: None,
                        next_timetabled: taken.filter(|ride| {
                            Some(ride.departure) != *departure || Some(ride.arrival) != *arrival
                        }),
                        extra_minutes: None,
                    },
                    None => unknown(None),
                })
            }
            (_, Some(r), LegTiming::Train(next)) => {
                let gap = whole_minutes(r.at, next.live_dep);
                let planned_gap = whole_minutes(r.sched_at, next.sched_dep);
                Some(if !r.served || !next.served {
                    unknown(Some(gap))
                } else {
                    match required_change(r, next, interchange, rules) {
                        Some(required) => LegConnection {
                            gap_minutes: Some(gap),
                            minimum_change_minutes: Some(required),
                            state: classify(gap, planned_gap, required, rules, next.departed),
                            relies_on_late_departure: late_departure_reliance(r, next, required),
                            next_timetabled: None,
                            extra_minutes: extra_in(rules, required),
                        },
                        None => unknown(Some(gap)),
                    }
                })
            }
        };
        out.push(connection);

        ready = match leg {
            LegTiming::Train(t) => Some(Ready {
                at: t.live_arr,
                sched_at: t.sched_arr,
                crs: Some(t.alight_crs.clone()),
                train: Some((t.uid.clone(), t.date)),
                served: t.served,
                walk_minutes: 0,
            }),
            LegTiming::Untracked {
                departure: Some(departure),
                arrival: Some(arrival),
                rides,
                ..
            } => {
                let at = ride_taken(rides, *departure, ready.as_ref().map(|r| r.at)).map_or_else(
                    || {
                        let start = ready.as_ref().map_or(*departure, |r| r.at.max(*departure));
                        start + (*arrival - *departure)
                    },
                    |ride| ride.arrival,
                );
                Some(Ready {
                    at,
                    sched_at: *arrival,
                    crs: None,
                    train: None,
                    served: true,
                    walk_minutes: walk_minutes(leg),
                })
            }
            // No times: nothing to start the next leg from.
            LegTiming::Untracked { .. } | LegTiming::Unknown => None,
        };
        ready_after.push(ready.as_ref().map(|r| r.at));
    }
    (out, ready_after)
}

/// One call of a train, as the leg needs it: its TIPLOC and the minutes
/// [`trip_plan_live::evaluate_chain`] works in.
struct Call {
    tiploc: String,
    sched_arr: Option<u32>,
    sched_dep: Option<u32>,
    work_arr: Option<u32>,
    work_dep: Option<u32>,
    can_board: bool,
    can_alight: bool,
}

/// `stops`' calls (passing points left out) as connections, the shape the
/// planning graph gives `evaluate_chain`: public minutes (else working)
/// and working minutes from the train's own service date.
fn chain_from_stops(uid: &str, date: NaiveDate, stops: &[JourneyStop]) -> Vec<Connection> {
    let minute =
        |at: Option<DateTime<Utc>>| at.and_then(|at| trip_plan_live::service_minute(date, at));
    let calls: Vec<Call> = stops
        .iter()
        .filter(|stop| !stop.timetable.passing_point)
        .filter_map(|stop| {
            Some(Call {
                tiploc: stop.tiploc.clone()?,
                sched_arr: minute(stop.timetable.scheduled_arrival()),
                sched_dep: minute(stop.timetable.scheduled_departure()),
                work_arr: minute(stop.timetable.working_minute_arrival),
                work_dep: minute(stop.timetable.working_minute_departure),
                can_board: stop.timetable.can_board,
                can_alight: stop.timetable.can_alight,
            })
        })
        .collect();
    calls
        .windows(2)
        .filter_map(|pair| {
            let (from, to) = (&pair[0], &pair[1]);
            Some(Connection {
                operator: schedule_query::OperatorId::UNKNOWN,
                uid: uid.to_string().into(),
                from_tiploc: from.tiploc.clone().into(),
                to_tiploc: to.tiploc.clone().into(),
                departure_min: from.sched_dep?,
                arrival_min: to.sched_arr?,
                working_departure_min: from.work_dep?,
                working_arrival_min: to.work_arr?,
                can_board: from.can_board,
                can_alight: to.can_alight,
            })
        })
        .collect()
}

/// A train leg's timing from its train's stops and live profile (`None`:
/// the timetable alone). `None` when the train doesn't call at both
/// stations, in order. On a train that calls at either twice, the calls are
/// the ones the leg's arrival is judged at (`leg_visit::choose`, with
/// `boarding`).
pub fn train_leg_timing(
    uid: &str,
    date: NaiveDate,
    stops: &[JourneyStop],
    board_crs: &str,
    alight_crs: &str,
    boarding: &BoardingHint,
    live: Option<&TrainLive>,
) -> Option<TrainLegTiming> {
    let crs_by_tiploc: HashMap<String, String> = stops
        .iter()
        .filter_map(|stop| {
            Some((
                normalize_tiploc(stop.tiploc.as_deref()?).to_ascii_uppercase(),
                stop.crs.clone()?,
            ))
        })
        .collect();
    let chain = chain_from_stops(uid, date, stops);
    let refs: Vec<&Connection> = chain.iter().collect();
    let timetable_only = TrainLive::default();
    let points = trip_plan_live::evaluate_chain(&refs, live.unwrap_or(&timetable_only));
    let at = |tiploc: &str, crs: &str| {
        crs_by_tiploc
            .get(&normalize_tiploc(tiploc).to_ascii_uppercase())
            .is_some_and(|c| c.eq_ignore_ascii_case(crs))
    };
    let chosen = leg_visit::choose(stops, board_crs, alight_crs, boarding);
    let minute =
        |at: Option<DateTime<Utc>>| at.and_then(|at| trip_plan_live::service_minute(date, at));
    let board_min = chosen.and_then(|c| minute(stops[c.board].timetable.scheduled_departure()));
    let alight_min = chosen.and_then(|c| minute(stops[c.alight].timetable.scheduled_arrival()));
    let board_index = points.iter().position(|p| {
        p.sched_dep.is_some()
            && at(&p.tiploc, board_crs)
            && (board_min.is_none() || p.sched_dep == board_min)
    })?;
    let board = &points[board_index];
    let alight = points[board_index + 1..].iter().find(|p| {
        p.sched_arr.is_some()
            && at(&p.tiploc, alight_crs)
            && (alight_min.is_none() || p.sched_arr == alight_min)
    })?;
    let instant =
        |minute: Option<u32>| minute.and_then(|m| trip_plan_live::service_instant(date, m));
    Some(TrainLegTiming {
        uid: uid.to_string(),
        date,
        board_crs: board_crs.to_ascii_uppercase(),
        board_tiploc: board.tiploc.clone(),
        alight_crs: alight_crs.to_ascii_uppercase(),
        sched_dep: instant(board.sched_dep)?,
        live_dep: instant(board.live_dep.or(board.sched_dep))?,
        sched_arr: instant(alight.sched_arr)?,
        live_arr: instant(alight.live_arr.or(alight.sched_arr))?,
        served: board.boards && alight.alights,
        departed: live
            .is_some_and(|live| live.departed_from(&board.tiploc, board.work_arr, board.work_dep)),
    })
}

/// One leg of a journey as read for `GET /Journeys/{id}`.
pub enum LegInput<'a> {
    Train {
        /// The leg's own stations, else its train's pin, else the train's
        /// own route.
        board_crs: Option<&'a str>,
        alight_crs: Option<&'a str>,
        /// `None` until a train is picked and identified.
        train: Option<TrainInput<'a>>,
    },
    Untracked {
        departure: Option<DateTime<Utc>>,
        arrival: Option<DateTime<Utc>>,
        /// A timetabled leg's rides (DS-237), in departure order; empty
        /// otherwise.
        rides: Vec<TimetabledRide>,
        /// The leg's transit mode is `walk`.
        walk: bool,
    },
}

/// A picked train's identity and stops (`TrackedTrainState`).
pub struct TrainInput<'a> {
    pub uid: &'a str,
    pub date: NaiveDate,
    pub stops: &'a [JourneyStop],
    /// What the leg stores about where it boards.
    pub boarding: BoardingHint,
}

static LIVE_CONFIG: LazyLock<LiveConfig> = LazyLock::new(LiveConfig::from_env);

/// Interchange data (MSN, fixed links) changes only with a reference-data
/// load, so one copy is kept for ten minutes. Off in unit tests, which
/// reseed it.
static INTERCHANGE_CACHE: LazyLock<Arc<GraphCache<InterchangeData>>> = LazyLock::new(|| {
    Arc::new(GraphCache::new(
        usize::from(!cfg!(test)),
        std::time::Duration::from_secs(600),
    ))
});

async fn interchange_data(pool: &PgPool) -> anyhow::Result<Arc<InterchangeData>> {
    let pool = pool.clone();
    INTERCHANGE_CACHE
        .get_or_build(
            NaiveDate::MIN,
            trip_planning::GraphMarker::default(),
            move || async move {
                let mut data = trip_planning::fetch_interchange_data(&pool).await?;
                // The Tube links as the planner charges them.
                crate::data::planner_operators::attribute_fixed_links(&mut data);
                crate::data::tube_link_walks::raise_or_warn(&pool, &mut data).await;
                Ok(Some(data))
            },
        )
        .await?
        .map(|(data, _)| data)
        .ok_or_else(|| anyhow::anyhow!("interchange data build returned nothing"))
}

/// Every leg's [`LegConnection`] for a journey (`None` for the first leg),
/// or `None` when it couldn't be worked out (the interchange data failed
/// to load), so the field is simply absent. Live data is read only for
/// trains whose leg departs inside the live window
/// ([`LiveConfig`]); a failure there falls back to the timetable.
pub async fn journey_connections(
    pool: &PgPool,
    legs: &[LegInput<'_>],
    now: DateTime<Utc>,
    extra: u32,
) -> Option<Vec<Option<LegConnection>>> {
    if legs.len() < 2 {
        return Some(legs.iter().map(|_| None).collect());
    }
    journey_timings(pool, legs, now, extra)
        .await
        .map(|timings| timings.connections)
}

/// A journey's legs judged on live times: each leg's [`LegTiming`], each
/// change's [`LegConnection`] (`None` for the first leg), and the
/// interchange data they were judged with. What `GET /Journeys/{id}`'s
/// `connection` and the mid-journey break logic (§5.3) both read.
#[derive(Debug, Clone)]
pub struct JourneyTimings {
    pub timings: Vec<LegTiming>,
    pub connections: Vec<Option<LegConnection>>,
    /// When the traveller is ready after each leg (`None` where unknown):
    /// a train's live arrival, an untracked leg's shifted arrival, a
    /// timetabled leg's re-timed one.
    pub ready_after: Vec<Option<DateTime<Utc>>>,
    pub interchange: Arc<InterchangeData>,
    pub rules: ConnectionRules,
}

impl JourneyTimings {
    /// The timings of `timings`' legs judged against `interchange`: their
    /// connections and when the traveller is ready after each.
    pub fn from_timings(
        timings: Vec<LegTiming>,
        interchange: Arc<InterchangeData>,
        rules: ConnectionRules,
    ) -> Self {
        let (connections, ready_after) = evaluate(&timings, &interchange, rules);
        Self {
            timings,
            connections,
            ready_after,
            interchange,
            rules,
        }
    }

    /// The minutes a change onto train leg `next` needs when arriving from
    /// `from_crs` (`None`: from a place, after a walk or a Tube ride) on
    /// another train: the station's minimum change time, or a fixed link
    /// plus that between two stations. `None` when it can't be judged.
    /// `walk_minutes`: the walk that ended at `at` ([`walk_minutes`]), 0
    /// for none.
    pub fn change_minutes(
        &self,
        from_crs: Option<&str>,
        at: DateTime<Utc>,
        next: &TrainLegTiming,
        walk_minutes: u32,
    ) -> Option<u32> {
        let ready = Ready {
            at,
            sched_at: at,
            crs: from_crs.map(str::to_ascii_uppercase),
            train: None,
            served: true,
            walk_minutes,
        };
        required_change(&ready, next, &self.interchange, self.rules)
    }

    /// Hysteresis for a change already judged missed (DS-638): `held` is
    /// the index of the leg a `connection_missed` break names (open, or
    /// dismissed and not yet cleared), and the change onto it stays
    /// [`ConnectionState::Missed`] while it works by less than
    /// [`RECOVERY_MARGIN_MINUTES`]. Only with [`ConnectionRules::tight`], and
    /// only once the onward train has left (what `missed` means under those
    /// rules): a train still there is `tight` or better and ends the break,
    /// as before. Never for a change judged `tight`, `missed` or `unknown`.
    /// `true` when it held the change.
    pub fn hold_missed(&mut self, held: usize) -> bool {
        if !self.rules.tight {
            return false;
        }
        let Some(LegTiming::Train(next)) = self.timings.get(held) else {
            return false;
        };
        if !next.departed {
            return false;
        }
        let Some(Some(connection)) = self.connections.get_mut(held) else {
            return false;
        };
        let near = matches!(
            connection.state,
            ConnectionState::Ok | ConnectionState::AtRisk
        ) && connection
            .slack_minutes()
            .is_some_and(|slack| (0..RECOVERY_MARGIN_MINUTES).contains(&slack));
        if near {
            connection.state = ConnectionState::Missed;
        }
        near
    }

    /// [`Self::change_minutes`] without the traveller's own extra minutes
    /// (DS-757): what the change needs of anyone. For judging whether a
    /// train can still be caught at all, which the buffer does not decide.
    pub fn change_minutes_unbuffered(
        &self,
        from_crs: Option<&str>,
        at: DateTime<Utc>,
        next: &TrainLegTiming,
        walk_minutes: u32,
    ) -> Option<u32> {
        let ready = Ready {
            at,
            sched_at: at,
            crs: from_crs.map(str::to_ascii_uppercase),
            train: None,
            served: true,
            walk_minutes,
        };
        let rules = ConnectionRules {
            extra_change_minutes: 0,
            ..self.rules
        };
        required_change(&ready, next, &self.interchange, rules)
    }
}

/// [`JourneyTimings`] for a journey, `None` when the interchange data
/// failed to load. See [`journey_connections`] for the live window.
pub async fn journey_timings(
    pool: &PgPool,
    legs: &[LegInput<'_>],
    now: DateTime<Utc>,
    extra: u32,
) -> Option<JourneyTimings> {
    let interchange = match interchange_data(pool).await {
        Ok(data) => data,
        Err(err) => {
            tracing::warn!(error = ?err, "could not read interchange data; no connection states");
            return None;
        }
    };
    let config = &*LIVE_CONFIG;
    let rules = connection_rules().with_extra(extra);

    // Timetable-only first, to find which trains are inside the live window.
    let resolved: Vec<Option<(&TrainInput<'_>, String, String)>> = legs
        .iter()
        .map(|leg| match leg {
            LegInput::Train {
                board_crs,
                alight_crs,
                train: Some(train),
            } => Some((train, (*board_crs)?.to_string(), (*alight_crs)?.to_string())),
            _ => None,
        })
        .collect();
    let mut wanted: HashMap<NaiveDate, HashSet<String>> = HashMap::new();
    if config.enabled {
        for (train, board, alight) in resolved.iter().flatten() {
            let Some(timing) = train_leg_timing(
                train.uid,
                train.date,
                train.stops,
                board,
                alight,
                &train.boarding,
                None,
            ) else {
                continue;
            };
            let window_start = now - chrono::Duration::minutes(config.lookback_minutes);
            let window_end = now + chrono::Duration::minutes(config.horizon_minutes);
            if timing.sched_arr >= window_start && timing.sched_dep <= window_end {
                wanted
                    .entry(train.date)
                    .or_default()
                    .insert(train.uid.to_string());
            }
        }
    }
    let mut lives: HashMap<(NaiveDate, String), TrainLive> = HashMap::new();
    for (date, uids) in wanted {
        let uids: Vec<String> = uids.into_iter().take(config.max_trains).collect();
        // With the tight rules a train that has left is told by the Push
        // Port too, not TRUST alone.
        let read = if rules.tight {
            trip_plan_live::fetch_train_lives_with_darwin(pool, date, &uids, config, now).await
        } else {
            trip_plan_live::fetch_train_lives(pool, date, &uids, config, now).await
        };
        match read {
            Ok(found) => {
                lives.extend(found.into_iter().map(|(uid, live)| ((date, uid), live)));
            }
            Err(err) => {
                tracing::warn!(error = ?err, %date, "could not read live train data; judging connections on the timetable");
            }
        }
    }

    let timings: Vec<LegTiming> = legs
        .iter()
        .zip(&resolved)
        .map(|(leg, resolved)| match (leg, resolved) {
            (
                LegInput::Untracked {
                    departure,
                    arrival,
                    rides,
                    walk,
                },
                _,
            ) => LegTiming::Untracked {
                departure: *departure,
                arrival: *arrival,
                rides: rides.clone(),
                walk: *walk,
            },
            (LegInput::Train { .. }, Some((train, board, alight))) => train_leg_timing(
                train.uid,
                train.date,
                train.stops,
                board,
                alight,
                &train.boarding,
                lives.get(&(train.date, train.uid.to_string())),
            )
            .map_or(LegTiming::Unknown, LegTiming::Train),
            (LegInput::Train { .. }, None) => LegTiming::Unknown,
        })
        .collect();
    Some(JourneyTimings::from_timings(timings, interchange, rules))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::data::journey::StopStatus;
    use schedule_query::{CallingPointKind, FixedLink};

    fn date() -> NaiveDate {
        NaiveDate::from_ymd_opt(2026, 10, 22).unwrap()
    }

    fn at(minute: u32) -> DateTime<Utc> {
        trip_plan_live::service_instant(date(), minute).unwrap()
    }

    fn interchange() -> InterchangeData {
        let mut data = InterchangeData::default();
        // York: MSN 5 (the default). Doncaster: 8. A bus stand: 99.
        data.change_time_by_tiploc.insert("DONC".to_string(), 8);
        data.change_time_by_tiploc.insert("BUSSTND".to_string(), 99);
        data.fixed_links_from_crs = schedule_query::index_fixed_links_both_ways([(
            "KGX".to_string(),
            FixedLink {
                only_without: schedule_query::OperatorId::UNKNOWN,
                operator: schedule_query::OperatorId::UNKNOWN,
                mode: "WALK".to_string(),
                to_crs: "STP".to_string(),
                minutes: 6,
                valid_from: "0000".to_string(),
                valid_to: "2359".to_string(),
                days_mask: "1111111".to_string(),
            },
        )]);
        data
    }

    #[expect(clippy::too_many_arguments, reason = "a test fixture")]
    fn train(
        uid: &str,
        board: (&str, &str),
        alight: &str,
        sched_dep: u32,
        live_dep: u32,
        sched_arr: u32,
        live_arr: u32,
        served: bool,
    ) -> LegTiming {
        LegTiming::Train(TrainLegTiming {
            uid: uid.to_string(),
            date: date(),
            board_crs: board.0.to_string(),
            board_tiploc: board.1.to_string(),
            alight_crs: alight.to_string(),
            sched_dep: at(sched_dep),
            live_dep: at(live_dep),
            sched_arr: at(sched_arr),
            live_arr: at(live_arr),
            served,
            departed: false,
        })
    }

    type Judged = Option<(Option<i64>, Option<u32>, ConnectionState)>;

    fn states(legs: &[LegTiming]) -> Vec<Judged> {
        evaluate_connections(legs, &interchange(), ConnectionRules::default())
            .into_iter()
            .map(|c| c.map(|c| (c.gap_minutes, c.minimum_change_minutes, c.state)))
            .collect()
    }

    #[test]
    fn a_change_with_room_to_spare_is_ok_and_names_the_msn() {
        let legs = [
            train("A1", ("KGX", "KNGX"), "YRK", 480, 480, 600, 600, true),
            train("B1", ("YRK", "YORK"), "EDB", 615, 615, 760, 760, true),
        ];
        assert_eq!(
            states(&legs),
            vec![None, Some((Some(15), Some(5), ConnectionState::Ok))]
        );
    }

    #[test]
    fn a_late_arrival_inside_the_msn_is_missed_even_with_minutes_to_spare() {
        // 12 late into York: 3 minutes left, MSN 5.
        let legs = [
            train("A1", ("KGX", "KNGX"), "YRK", 480, 480, 600, 612, true),
            train("B1", ("YRK", "YORK"), "EDB", 615, 615, 760, 760, true),
        ];
        assert_eq!(
            states(&legs)[1],
            Some((Some(3), Some(5), ConnectionState::Missed))
        );
    }

    #[test]
    fn a_late_next_train_is_credited() {
        // 12 late in, but the next train is 10 late too.
        let legs = [
            train("A1", ("KGX", "KNGX"), "YRK", 480, 480, 600, 612, true),
            train("B1", ("YRK", "YORK"), "EDB", 615, 625, 760, 770, true),
        ];
        assert_eq!(
            states(&legs)[1],
            Some((Some(13), Some(5), ConnectionState::Ok))
        );
    }

    #[test]
    fn delays_eating_into_the_slack_put_it_at_risk() {
        // 15 booked, 7 late: 8 left, 3 over the MSN.
        let legs = [
            train("A1", ("KGX", "KNGX"), "YRK", 480, 480, 600, 607, true),
            train("B1", ("YRK", "YORK"), "EDB", 615, 615, 760, 760, true),
        ];
        assert_eq!(states(&legs)[1].unwrap().2, ConnectionState::Ok);
        let legs = [
            train("A1", ("KGX", "KNGX"), "YRK", 480, 480, 600, 608, true),
            train("B1", ("YRK", "YORK"), "EDB", 615, 615, 760, 760, true),
        ];
        assert_eq!(states(&legs)[1].unwrap().2, ConnectionState::AtRisk);
    }

    #[test]
    fn a_change_booked_tight_is_at_risk_not_missed_until_it_gets_worse() {
        // Booked 6 minutes at Doncaster (MSN 8).
        let legs = [
            train("A1", ("KGX", "KNGX"), "DON", 480, 480, 580, 580, true),
            train("B1", ("DON", "DONC"), "SHF", 586, 586, 620, 620, true),
        ];
        assert_eq!(
            states(&legs)[1],
            Some((Some(6), Some(8), ConnectionState::AtRisk))
        );
        let legs = [
            train("A1", ("KGX", "KNGX"), "DON", 480, 480, 580, 582, true),
            train("B1", ("DON", "DONC"), "SHF", 586, 586, 620, 620, true),
        ];
        assert_eq!(states(&legs)[1].unwrap().2, ConnectionState::Missed);
    }

    #[test]
    fn a_change_made_only_by_a_late_next_train_is_ok_and_flagged() {
        // On time into York at 10:00 (MSN 5); the 10:03 is 12 late.
        let legs = [
            train("A1", ("KGX", "KNGX"), "YRK", 480, 480, 600, 600, true),
            train("B1", ("YRK", "YORK"), "EDB", 603, 615, 760, 772, true),
        ];
        let connection = evaluate_connections(&legs, &interchange(), ConnectionRules::default())[1]
            .clone()
            .unwrap();
        assert_eq!(connection.state, ConnectionState::Ok);
        assert_eq!(
            connection.relies_on_late_departure,
            Some(trip_plan_live::LateDepartureReliance {
                scheduled_departure: at(603),
                expected_departure: at(615),
                delay_minutes: 12,
                slack_if_on_time_minutes: -2,
            })
        );
        let json = serde_json::to_value(&connection).unwrap();
        assert_eq!(json["reliesOnLateDeparture"]["delayMinutes"], 12);
        assert_eq!(json["reliesOnLateDeparture"]["slackIfOnTimeMinutes"], -2);
    }

    #[test]
    fn a_late_next_train_is_flagged_only_when_its_booked_time_would_be_missed() {
        let legs = [
            train("A1", ("KGX", "KNGX"), "YRK", 480, 480, 600, 612, true),
            train("B1", ("YRK", "YORK"), "EDB", 615, 625, 760, 770, true),
        ];
        let connections = evaluate_connections(&legs, &interchange(), ConnectionRules::default());
        let connection = connections[1].as_ref().unwrap();
        // 12 late in: on time, the 10:15 would be missed, so it IS flagged.
        assert!(connection.relies_on_late_departure.is_some());
        let legs = [
            train("A1", ("KGX", "KNGX"), "YRK", 480, 480, 600, 600, true),
            train("B1", ("YRK", "YORK"), "EDB", 615, 625, 760, 770, true),
        ];
        let connections = evaluate_connections(&legs, &interchange(), ConnectionRules::default());
        let connection = connections[1].as_ref().unwrap();
        assert_eq!(connection.state, ConnectionState::Ok);
        assert_eq!(connection.relies_on_late_departure, None);
        let json = serde_json::to_value(connection).unwrap();
        assert!(json.get("reliesOnLateDeparture").is_none(), "{json}");
    }

    #[test]
    fn staying_aboard_a_late_train_is_never_flagged() {
        let legs = [
            train("A1", ("KGX", "KNGX"), "YRK", 480, 480, 600, 610, true),
            train("A1", ("YRK", "YORK"), "EDB", 602, 612, 760, 770, true),
        ];
        let connections = evaluate_connections(&legs, &interchange(), ConnectionRules::default());
        assert_eq!(
            connections[1].as_ref().unwrap().relies_on_late_departure,
            None
        );
    }

    #[test]
    fn staying_on_the_same_train_needs_no_change_time() {
        let legs = [
            train("A1", ("KGX", "KNGX"), "YRK", 480, 480, 600, 610, true),
            train("A1", ("YRK", "YORK"), "EDB", 602, 612, 760, 770, true),
        ];
        assert_eq!(
            states(&legs)[1],
            Some((Some(2), Some(0), ConnectionState::Ok))
        );
    }

    #[test]
    fn a_fixed_link_is_read_both_ways_and_adds_the_msn() {
        // Arrive St Pancras, walk to King's Cross (stored KGX -> STP): 6 + 5.
        let legs = [
            train("A1", ("SHF", "SHEFFLD"), "STP", 480, 480, 600, 600, true),
            train("B1", ("KGX", "KNGX"), "YRK", 615, 615, 730, 730, true),
        ];
        assert_eq!(
            states(&legs)[1],
            Some((Some(15), Some(11), ConnectionState::Ok))
        );
        // Five late into St Pancras: 10 minutes, the link needs 11.
        let legs = [
            train("A1", ("SHF", "SHEFFLD"), "STP", 480, 480, 600, 605, true),
            train("B1", ("KGX", "KNGX"), "YRK", 615, 615, 730, 730, true),
        ];
        assert_eq!(states(&legs)[1].unwrap().2, ConnectionState::Missed);
    }

    #[test]
    fn unjudgeable_changes_are_unknown() {
        // Two stations with no link, a no-interchange stand, a cancelled
        // train, a leg with no train.
        let no_link = [
            train("A1", ("SHF", "SHEFFLD"), "LDS", 480, 480, 600, 600, true),
            train("B1", ("YRK", "YORK"), "EDB", 615, 615, 760, 760, true),
        ];
        assert_eq!(
            states(&no_link)[1],
            Some((Some(15), None, ConnectionState::Unknown))
        );
        let stand = [
            train("A1", ("SHF", "SHEFFLD"), "XBS", 480, 480, 600, 600, true),
            train("B1", ("XBS", "BUSSTND"), "EDB", 615, 615, 760, 760, true),
        ];
        assert_eq!(states(&stand)[1].unwrap().2, ConnectionState::Unknown);
        let cancelled = [
            train("A1", ("KGX", "KNGX"), "YRK", 480, 480, 600, 600, false),
            train("B1", ("YRK", "YORK"), "EDB", 615, 615, 760, 760, true),
        ];
        assert_eq!(states(&cancelled)[1].unwrap().2, ConnectionState::Unknown);
        let unpicked = [
            train("A1", ("KGX", "KNGX"), "YRK", 480, 480, 600, 600, true),
            LegTiming::Unknown,
            train("B1", ("YRK", "YORK"), "EDB", 615, 615, 760, 760, true),
        ];
        assert_eq!(
            states(&unpicked),
            vec![
                None,
                Some((None, None, ConnectionState::Unknown)),
                Some((None, None, ConnectionState::Unknown)),
            ]
        );
    }

    #[test]
    fn an_untracked_leg_shifts_and_the_next_train_is_judged_from_it() {
        // Arrive KGX 10 late at 10:10; a 15-minute Tube ride planned
        // 10:05-10:20 now ends 10:25; the 10:28 from Euston (MSN 5) is
        // missed, which the ride's own planned times would have hidden.
        let legs = [
            train("A1", ("YRK", "YORK"), "KGX", 480, 480, 600, 610, true),
            LegTiming::Untracked {
                departure: Some(at(605)),
                arrival: Some(at(620)),
                rides: Vec::new(),
                walk: false,
            },
            train("B1", ("EUS", "EUSTON"), "MAN", 628, 628, 760, 760, true),
        ];
        assert_eq!(
            states(&legs),
            vec![
                None,
                Some((Some(-5), None, ConnectionState::Ok)),
                Some((Some(3), Some(5), ConnectionState::Missed)),
            ]
        );
    }

    /// A timetabled Tube leg planned 10:05-10:20, its line every five
    /// minutes from 10:05 (DS-237).
    fn timetabled_tube() -> LegTiming {
        LegTiming::Untracked {
            departure: Some(at(605)),
            arrival: Some(at(620)),
            rides: (0..6)
                .map(|n| TimetabledRide {
                    departure: at(605 + 5 * n),
                    arrival: at(620 + 5 * n),
                })
                .collect(),
            walk: false,
        }
    }

    #[test]
    fn a_late_train_re_times_a_timetabled_leg_to_its_next_ride() {
        // Into KGX at 10:12, twelve late: the 10:05 Tube is gone, the next
        // is 10:15, in at 10:30, so the 10:33 from Euston (MSN 5) is
        // missed. Shifting the planned ride (10:12 to 10:27) would have
        // called it at risk.
        let legs = [
            train("A1", ("YRK", "YORK"), "KGX", 480, 480, 600, 612, true),
            timetabled_tube(),
            train("B1", ("EUS", "EUSTON"), "MAN", 633, 633, 760, 760, true),
        ];
        assert_eq!(
            states(&legs),
            vec![
                None,
                Some((Some(3), None, ConnectionState::Ok)),
                Some((Some(3), Some(5), ConnectionState::Missed)),
            ]
        );
        let connections = evaluate_connections(&legs, &interchange(), ConnectionRules::default());
        assert_eq!(
            connections[1].as_ref().unwrap().next_timetabled,
            Some(TimetabledRide {
                departure: at(615),
                arrival: at(630),
            }),
            "the ride taken, not the planned one"
        );
        let (_, ready) = evaluate(&legs, &interchange(), ConnectionRules::default());
        assert_eq!(ready[1], Some(at(630)));
    }

    #[test]
    fn on_time_a_timetabled_leg_is_its_planned_ride() {
        let legs = [
            train("A1", ("YRK", "YORK"), "KGX", 480, 480, 600, 600, true),
            timetabled_tube(),
            train("B1", ("EUS", "EUSTON"), "MAN", 633, 633, 760, 760, true),
        ];
        let connections = evaluate_connections(&legs, &interchange(), ConnectionRules::default());
        let onto_tube = connections[1].as_ref().unwrap();
        assert_eq!(onto_tube.gap_minutes, Some(5));
        assert_eq!(
            onto_tube.next_timetabled, None,
            "the planned ride: nothing to say"
        );
        assert_eq!(
            connections[2].as_ref().unwrap().state,
            ConnectionState::Ok,
            "13 minutes from 10:20"
        );
    }

    #[test]
    fn past_its_last_ride_a_timetabled_leg_shifts_like_any_untracked_leg() {
        // In at 11:00: no ride read leaves that late, so the 15-minute
        // ride shifts to end 11:15.
        let legs = [
            train("A1", ("YRK", "YORK"), "KGX", 480, 480, 600, 660, true),
            timetabled_tube(),
            train("B1", ("EUS", "EUSTON"), "MAN", 700, 700, 760, 760, true),
        ];
        let (connections, ready) = evaluate(&legs, &interchange(), ConnectionRules::default());
        assert_eq!(ready[1], Some(at(675)));
        assert_eq!(connections[1].as_ref().unwrap().next_timetabled, None);
    }

    fn stop(crs: &str, tiploc: &str, arr: Option<u32>, dep: Option<u32>) -> JourneyStop {
        let mut s = crate::data::journey::test_support::stop(
            crs,
            tiploc,
            CallingPointKind::Intermediate,
            None,
        );
        s.timetable.working_minute_arrival = arr.map(at);
        s.timetable.working_minute_departure = dep.map(at);
        s.stop_status = StopStatus::Scheduled;
        s
    }

    #[test]
    fn a_train_legs_timing_comes_from_its_own_calls_with_live_data_applied() {
        let stops = vec![
            stop("KGX", "KNGX", None, Some(480)),
            stop("PBO", "PBRO", Some(530), Some(531)),
            stop("YRK", "YORK", Some(600), Some(602)),
            stop("EDB", "EDINBUR", Some(760), None),
        ];
        let timing = train_leg_timing(
            "A1",
            date(),
            &stops,
            "PBO",
            "YRK",
            &BoardingHint::default(),
            None,
        )
        .unwrap();
        assert_eq!(timing.board_tiploc, "PBRO");
        assert_eq!((timing.sched_dep, timing.live_dep), (at(531), at(531)));
        assert_eq!((timing.sched_arr, timing.live_arr), (at(600), at(600)));
        assert!(timing.served);

        // 9 late leaving Peterborough: carried forward to York.
        let mut late = stops.clone();
        late[1].actual_departure = Some(at(540));
        late[1].last_event_type = Some("DEPARTURE".to_string());
        late[1].delay_minutes = Some(9);
        let live = trip_plan_live::train_live(trip_plan_live::TrainLiveInput {
            date: date(),
            stops: &late,
            status: Some("en_route"),
            state_updated_at: None,
            reasons: &[],
            darwin: &[],
        });
        let timing = train_leg_timing(
            "A1",
            date(),
            &stops,
            "PBO",
            "YRK",
            &BoardingHint::default(),
            Some(&live),
        )
        .unwrap();
        assert_eq!(timing.live_dep, at(540));
        assert_eq!(timing.live_arr, at(609));

        // Not calling at the destination after the origin: no timing.
        assert!(
            train_leg_timing(
                "A1",
                date(),
                &stops,
                "YRK",
                "PBO",
                &BoardingHint::default(),
                None
            )
            .is_none()
        );
    }

    /// The calls a connection is judged on are the ones the leg's arrival is
    /// (`leg_visit`).
    #[test]
    fn a_train_calling_twice_is_timed_at_the_legs_own_calls() {
        let stops = vec![
            stop("EUS", "EUSTON", None, Some(600)),
            stop("MKC", "MKNSCEN", Some(630), Some(631)),
            stop("NMP", "NMPTN", Some(650), Some(651)),
            stop("MKC", "MKNSCEN", Some(670), Some(671)),
            stop("STA", "STAFFRD", Some(700), None),
        ];
        let timing = |from: &str, to: &str, hint: &BoardingHint| {
            let timing = train_leg_timing("A1", date(), &stops, from, to, hint, None).unwrap();
            (timing.sched_dep, timing.sched_arr)
        };
        let unknown = BoardingHint::default();
        assert_eq!(timing("EUS", "MKC", &unknown), (at(600), at(630)));
        assert_eq!(timing("MKC", "STA", &unknown), (at(631), at(700)));
        let later = BoardingHint {
            service_date: Some(date()),
            depart_after: "11:00".parse().ok(),
            ..BoardingHint::default()
        };
        assert_eq!(timing("MKC", "STA", &later), (at(671), at(700)));
        // The calls the arrival was judged at, whatever these times say.
        let nth = |index, of| leg_visit::Nth { index, of };
        let chosen = BoardingHint {
            chosen: Some(leg_visit::ChosenCalls {
                board: nth(0, 2),
                alight: nth(0, 1),
            }),
            ..later
        };
        assert_eq!(timing("MKC", "STA", &chosen), (at(631), at(700)));
    }

    /// The train now ends at York, whose departure board shows it cancelled:
    /// the leg to York still works, so it opens no break.
    #[test]
    fn alighting_where_a_train_now_ends_short_is_no_break() {
        let stops = vec![
            stop("KGX", "KNGX", None, Some(480)),
            stop("PBO", "PBRO", Some(530), Some(531)),
            stop("YRK", "YORK", Some(600), Some(602)),
            stop("EDB", "EDINBUR", Some(760), None),
        ];
        let mut cut_short = stops.clone();
        let york = cut_short
            .iter_mut()
            .find(|stop| stop.crs.as_deref() == Some("YRK"))
            .unwrap();
        york.board = Some(crate::data::stop_board::StopBoard {
            delay_reason: None,
            cancel_reason: None,
            is_cancelled: true,
            delay_minutes: None,
            estimated: "Cancelled".to_string(),
            observed_at: at(500),
        });
        let live = trip_plan_live::train_live(trip_plan_live::TrainLiveInput {
            date: date(),
            stops: &cut_short,
            status: Some("en_route"),
            state_updated_at: None,
            reasons: &[],
            darwin: &[],
        });
        let timing = train_leg_timing(
            "A1",
            date(),
            &stops,
            "PBO",
            "YRK",
            &BoardingHint::default(),
            Some(&live),
        )
        .unwrap();
        assert!(timing.served, "the train still arrives");
        let detected = |timing: TrainLegTiming| {
            crate::data::journey_breaks::detect(
                &[crate::data::journey_breaks::LegFacts {
                    leg_id: 1,
                    is_train: true,
                    trains_id: Some(1),
                    whole_cancelled: false,
                    skipped: false,
                    travelled: false,
                    arrived: false,
                }],
                &[LegTiming::Train(timing)],
                &[None],
            )
            .map(|found| found.cause)
        };
        assert_eq!(detected(timing.clone()), None);
        assert_eq!(
            detected(TrainLegTiming {
                served: false,
                ..timing
            }),
            Some(crate::data::journey_breaks::Cause::PartCancelled)
        );
    }

    const TIGHT: ConnectionRules = ConnectionRules {
        tight: true,
        extra_change_minutes: 0,
    };

    fn rank(state: ConnectionState) -> u8 {
        match state {
            ConnectionState::Ok => 0,
            ConnectionState::AtRisk => 1,
            ConnectionState::Tight => 2,
            ConnectionState::Missed => 3,
            ConnectionState::Unknown => unreachable!("classify never answers unknown"),
        }
    }

    /// The change from the owner's journey: booked 12 minutes, 5 needed;
    /// `delay` minutes late takes that many off the gap.
    fn classified(delay: i64, rules: ConnectionRules, gone: bool) -> ConnectionState {
        classify(12 - delay, 12, 5, rules, gone)
    }

    #[test]
    fn a_change_that_cannot_be_made_is_tight_until_its_train_has_gone() {
        use ConnectionState::{AtRisk, Missed, Ok, Tight};
        let on = |delay| classified(delay, TIGHT, false);
        assert_eq!(on(0), Ok);
        assert_eq!(on(4), Ok);
        // 7 late: 5 minutes of gap for the 5 needed, nothing to spare.
        assert_eq!(on(5), AtRisk);
        assert_eq!(on(7), AtRisk);
        // 8 and 9 late: under the 5 needed, but the train is still there.
        assert_eq!(on(8), Tight);
        assert_eq!(on(9), Tight);
        // Past its estimated departure, with no departure reported: still tight.
        for delay in 13..=30 {
            assert_eq!(on(delay), Tight, "{delay} late");
        }
        // Gone (left, or cancelled): missed, whatever the gap.
        for delay in 8..=30 {
            assert_eq!(classified(delay, TIGHT, true), Missed, "{delay} late");
        }
        // A train that left is still not missed while the gap covers it.
        assert_eq!(classified(7, TIGHT, true), AtRisk);
        assert_eq!(classified(0, TIGHT, true), Ok);
    }

    #[test]
    fn with_the_switch_off_the_judgement_is_as_it_was() {
        use ConnectionState::{AtRisk, Missed, Ok};
        let off = |delay| classified(delay, ConnectionRules::default(), false);
        assert_eq!(off(0), Ok);
        assert_eq!(off(7), AtRisk);
        // Under the needed time is missed, the train gone or not.
        for delay in 8..=30 {
            assert_eq!(off(delay), Missed, "{delay} late");
            assert_eq!(
                classified(delay, ConnectionRules::default(), true),
                Missed,
                "{delay} late"
            );
        }
    }

    #[test]
    fn a_change_booked_below_the_minimum_stays_at_risk_not_tight_while_no_worse() {
        // Booked 3 against 5 needed: at risk as it always was, and tight
        // only once it gets worse than booked.
        let on = |gap| classify(gap, 3, 5, TIGHT, false);
        assert_eq!(on(3), ConnectionState::AtRisk);
        assert_eq!(on(2), ConnectionState::Tight);
        assert_eq!(on(-1), ConnectionState::Tight);
        assert_eq!(classify(2, 3, 5, TIGHT, true), ConnectionState::Missed);
    }

    #[test]
    fn more_delay_never_improves_a_change() {
        for rules in [ConnectionRules::default(), TIGHT] {
            for planned_gap in [-3, 0, 3, 5, 12, 20] {
                for required in [0, 3, 5, 8] {
                    for gone_from in [0, 6, 10, 40] {
                        let mut worst = 0;
                        for delay in 0..=40_i64 {
                            let state = classify(
                                planned_gap - delay,
                                planned_gap,
                                required,
                                rules,
                                delay >= gone_from,
                            );
                            assert!(
                                rank(state) >= worst,
                                "improved at {delay} late: planned {planned_gap}, needs {required}, gone from {gone_from}, {rules:?}"
                            );
                            worst = rank(state);
                        }
                    }
                }
            }
        }
    }

    /// The owner's journey (2026-11-28): a train into Euston 12:27, a walk of
    /// 3, a Tube ride of 17 and a walk of 2 (12:49 at Vauxhall), then the
    /// 13:01 from Vauxhall, MSN 5. `delay` is the first train's;
    /// `last_walk` whether the last leg is a walk (else a Tube ride).
    fn owner_journey(delay: u32, last_walk: bool, departed: bool) -> Vec<LegTiming> {
        let untracked = |from: u32, minutes: u32, walk: bool| LegTiming::Untracked {
            departure: Some(at(from)),
            arrival: Some(at(from + minutes)),
            rides: Vec::new(),
            walk,
        };
        let mut onward = train("L5", ("VXH", "VAUXHLM"), "WAT", 781, 781, 810, 810, true);
        if let LegTiming::Train(t) = &mut onward {
            t.departed = departed;
        }
        vec![
            train(
                "L1",
                ("MAN", "MNCRPIC"),
                "EUS",
                600,
                600,
                747,
                747 + delay,
                true,
            ),
            untracked(747, 3, true),
            untracked(750, 17, false),
            untracked(767, 2, last_walk),
            onward,
        ]
    }

    fn onward_judgement(legs: &[LegTiming], rules: ConnectionRules) -> (i64, u32, ConnectionState) {
        let connection = evaluate_connections(legs, &interchange(), rules)
            .pop()
            .flatten()
            .expect("a connection");
        (
            connection.gap_minutes.expect("a gap"),
            connection.minimum_change_minutes.expect("a requirement"),
            connection.state,
        )
    }

    #[test]
    fn the_owners_journey_is_as_it_was_with_the_switch_off() {
        let off = |delay| {
            onward_judgement(
                &owner_journey(delay, true, false),
                ConnectionRules::default(),
            )
        };
        assert_eq!(off(0), (12, 5, ConnectionState::Ok));
        assert_eq!(off(7), (5, 5, ConnectionState::AtRisk));
        assert_eq!(off(8), (4, 5, ConnectionState::Missed));
        assert_eq!(off(9), (3, 5, ConnectionState::Missed));
    }

    #[test]
    fn a_walk_before_the_change_is_not_charged_on_top_of_the_minimum_change_time() {
        let on =
            |delay, last_walk| onward_judgement(&owner_journey(delay, last_walk, false), TIGHT);
        // The last leg is a 2 minute walk: 3 of the 5 minutes are still owed.
        assert_eq!(on(0, true), (12, 3, ConnectionState::Ok));
        assert_eq!(on(7, true), (5, 3, ConnectionState::AtRisk));
        assert_eq!(on(9, true), (3, 3, ConnectionState::AtRisk));
        assert_eq!(on(10, true), (2, 3, ConnectionState::Tight));
        // A Tube ride last is not the change itself: all 5 are owed.
        assert_eq!(on(7, false), (5, 5, ConnectionState::AtRisk));
        assert_eq!(on(8, false), (4, 5, ConnectionState::Tight));
        assert_eq!(on(9, false), (3, 5, ConnectionState::Tight));
        // The train has left: missed.
        let gone = |delay| onward_judgement(&owner_journey(delay, false, true), TIGHT).2;
        assert_eq!(gone(8), ConnectionState::Missed);
        assert_eq!(gone(7), ConnectionState::AtRisk);
    }

    #[test]
    fn a_walk_longer_than_the_minimum_change_time_owes_nothing_more() {
        let legs = |walk_minutes: u32| {
            vec![
                train("A1", ("KGX", "KNGX"), "YRK", 480, 480, 600, 600, true),
                LegTiming::Untracked {
                    departure: Some(at(600)),
                    arrival: Some(at(600 + walk_minutes)),
                    rides: Vec::new(),
                    walk: true,
                },
                train("B1", ("YRK", "YORK"), "EDB", 620, 620, 700, 700, true),
            ]
        };
        let (_, off, _) = onward_judgement(&legs(8), ConnectionRules::default());
        let (_, on, _) = onward_judgement(&legs(8), TIGHT);
        assert_eq!((off, on), (5, 0));
        assert_eq!(onward_judgement(&legs(2), TIGHT).1, 3);
    }

    #[test]
    fn more_delay_never_improves_the_owners_journey() {
        for rules in [ConnectionRules::default(), TIGHT] {
            let mut worst = 0;
            for delay in 0..=30 {
                let state = onward_judgement(&owner_journey(delay, true, false), rules).2;
                assert!(rank(state) >= worst, "improved at {delay} late, {rules:?}");
                worst = rank(state);
            }
        }
    }

    fn with_extra(rules: ConnectionRules, extra: u32) -> ConnectionRules {
        ConnectionRules {
            extra_change_minutes: extra,
            ..rules
        }
    }

    #[test]
    fn the_extra_is_carried_only_with_the_tight_rules() {
        assert_eq!(
            ConnectionRules::default()
                .with_extra(10)
                .extra_change_minutes,
            0
        );
        assert_eq!(TIGHT.with_extra(10).extra_change_minutes, 10);
        assert_eq!(TIGHT.with_extra(0), TIGHT);
    }

    /// The owner's journey (booked 12 minutes, MSN 5, a 2 minute walk last,
    /// so 3 owed) with the traveller's extra minutes: they are added to
    /// what the change needs, after the walk.
    #[test]
    fn the_owners_journey_with_extra_change_minutes() {
        use ConnectionState::{AtRisk, Missed, Ok, Tight};
        let on = |delay, extra| {
            onward_judgement(&owner_journey(delay, true, false), with_extra(TIGHT, extra))
        };
        assert_eq!(on(0, 0), (12, 3, Ok));
        // 5 extra: 8 needed, 4 to spare booked.
        assert_eq!(on(0, 5), (12, 8, Ok));
        assert_eq!(on(1, 5), (11, 8, Ok));
        assert_eq!(on(4, 5), (8, 8, AtRisk));
        assert_eq!(on(5, 5), (7, 8, Tight));
        // 10 extra: 13 needed against the 12 booked. Booked below what
        // they need, so at risk from the start (the existing rule), tight
        // once it is any worse, and missed only once the train has gone.
        assert_eq!(on(0, 10), (12, 13, AtRisk));
        assert_eq!(on(1, 10), (11, 13, Tight));
        let gone = onward_judgement(&owner_journey(1, true, true), with_extra(TIGHT, 10));
        assert_eq!(gone, (11, 13, Missed));
        // A Tube ride last: all 5, and the extra on top.
        let tube = onward_judgement(&owner_journey(0, false, false), with_extra(TIGHT, 5));
        assert_eq!(tube, (12, 10, Ok));
    }

    #[test]
    fn extra_minutes_are_ignored_with_the_switch_off() {
        let off = ConnectionRules::default();
        for delay in 0..=30 {
            for extra in [5, 30] {
                assert_eq!(
                    onward_judgement(&owner_journey(delay, true, false), with_extra(off, extra)),
                    onward_judgement(&owner_journey(delay, true, false), off),
                    "{delay} late, {extra} extra"
                );
            }
        }
    }

    /// More extra never improves a change, at any delay, and what the change
    /// needs rises by exactly the extra (tight) or not at all (off).
    #[test]
    fn more_extra_never_improves_a_change_and_adds_exactly_itself() {
        for last_walk in [true, false] {
            for (rules, applies) in [(ConnectionRules::default(), false), (TIGHT, true)] {
                for delay in 0..=30 {
                    let base = onward_judgement(&owner_journey(delay, last_walk, false), rules);
                    let mut worst = rank(base.2);
                    for extra in 1..=30 {
                        let (gap, required, state) = onward_judgement(
                            &owner_journey(delay, last_walk, false),
                            with_extra(rules, extra),
                        );
                        assert_eq!(gap, base.0);
                        assert_eq!(required, base.1 + if applies { extra } else { 0 });
                        assert!(
                            rank(state) >= worst,
                            "improved at {delay} late, {extra} extra, {rules:?}"
                        );
                        worst = rank(state);
                    }
                }
            }
        }
    }

    #[test]
    fn extra_minutes_are_added_at_a_station_and_on_a_fixed_link_but_not_aboard() {
        let rules = with_extra(TIGHT, 4);
        let needs = |legs: &[LegTiming]| {
            let connection = evaluate_connections(legs, &interchange(), rules)
                .pop()
                .flatten()
                .expect("a connection");
            (connection.minimum_change_minutes, connection.extra_minutes)
        };
        // At a station: the MSN 5 and the extra.
        let station = [
            train("A1", ("KGX", "KNGX"), "YRK", 480, 480, 600, 600, true),
            train("B1", ("YRK", "YORK"), "EDB", 615, 615, 760, 760, true),
        ];
        assert_eq!(needs(&station), (Some(9), Some(4)));
        // A fixed link: its 6 minutes, the MSN 5 and the extra.
        let link = [
            train("A1", ("SHF", "SHEFFLD"), "STP", 480, 480, 600, 600, true),
            train("B1", ("KGX", "KNGX"), "YRK", 615, 615, 730, 730, true),
        ];
        assert_eq!(needs(&link), (Some(15), Some(4)));
        // Staying aboard needs nothing, extra included.
        let aboard = [
            train("A1", ("KGX", "KNGX"), "YRK", 480, 480, 600, 610, true),
            train("A1", ("YRK", "YORK"), "EDB", 602, 612, 760, 770, true),
        ];
        assert_eq!(needs(&aboard), (Some(0), None));
        // A station that allows no interchange is still not judged.
        let stand = [
            train("A1", ("SHF", "SHEFFLD"), "XBS", 480, 480, 600, 600, true),
            train("B1", ("XBS", "BUSSTND"), "EDB", 615, 615, 760, 760, true),
        ];
        assert_eq!(needs(&stand), (None, None));
        // The serialised connection names the extra only when there is one.
        let with = evaluate_connections(&station, &interchange(), rules)[1]
            .clone()
            .unwrap();
        assert_eq!(serde_json::to_value(&with).unwrap()["extraMinutes"], 4);
        let without = evaluate_connections(&station, &interchange(), TIGHT)[1]
            .clone()
            .unwrap();
        assert!(
            serde_json::to_value(&without)
                .unwrap()
                .get("extraMinutes")
                .is_none()
        );
    }

    #[test]
    fn every_minute_is_an_instant_floored_to_its_minute() {
        let t = |text: &str| -> DateTime<Utc> { text.parse().unwrap() };
        assert_eq!(floor_minute(t("1970-01-01T00:00:59Z")), 0);
        assert_eq!(floor_minute(t("1969-12-31T23:59:59Z")), -1);
        // A difference of two floored minutes, never a truncated duration:
        // 10:04:50 to 10:10:00 is 6, as 10:04 to 10:10 on the minute grid
        // every live time is on.
        assert_eq!(
            whole_minutes(t("2026-10-22T10:04:50Z"), t("2026-10-22T10:10:00Z")),
            6
        );
        assert_eq!(
            whole_minutes(t("2026-10-22T10:00:30Z"), t("2026-10-22T10:05:10Z")),
            5
        );
        // A negative gap is floored too: truncating 20 seconds short toward
        // zero read 0, which made a train leaving first look catchable.
        assert_eq!(
            whole_minutes(t("2026-10-22T10:06:10Z"), t("2026-10-22T10:05:50Z")),
            -1
        );
        // Gaps add up: a to b plus b to c is a to c.
        let (a, b, c) = (
            t("2026-10-22T10:00:40Z"),
            t("2026-10-22T10:03:20Z"),
            t("2026-10-22T10:07:10Z"),
        );
        assert_eq!(
            whole_minutes(a, b) + whole_minutes(b, c),
            whole_minutes(a, c)
        );
        // A walk's planned minutes follow the same rule.
        let walk = LegTiming::Untracked {
            departure: Some(t("2026-10-22T10:00:40Z")),
            arrival: Some(t("2026-10-22T10:04:10Z")),
            rides: Vec::new(),
            walk: true,
        };
        assert_eq!(walk_minutes(&walk), 4);
    }

    /// Train A1 into York, booked 15 minutes before B1 leaves (MSN 5):
    /// `delay` minutes late into York; `departed`, whether B1 has left.
    fn york_change(delay: u32, departed: bool, rules: ConnectionRules) -> JourneyTimings {
        let mut onward = train("B1", ("YRK", "YORK"), "EDB", 615, 615, 760, 760, true);
        if let LegTiming::Train(t) = &mut onward {
            t.departed = departed;
        }
        JourneyTimings::from_timings(
            vec![
                train(
                    "A1",
                    ("KGX", "KNGX"),
                    "YRK",
                    480,
                    480,
                    600,
                    600 + delay,
                    true,
                ),
                onward,
            ],
            Arc::new(interchange()),
            rules,
        )
    }

    fn held_state(delay: u32, departed: bool, rules: ConnectionRules) -> (bool, ConnectionState) {
        let mut timings = york_change(delay, departed, rules);
        let held = timings.hold_missed(1);
        (held, timings.connections[1].as_ref().unwrap().state)
    }

    #[test]
    fn a_held_change_stays_missed_only_at_exactly_the_minimum() {
        use ConnectionState::{AtRisk, Missed};
        // 11 late: 4 minutes for the 5 needed, and B1 has gone.
        assert_eq!(held_state(11, true, TIGHT), (false, Missed));
        // 10 late: exactly the 5 needed. Left alone it is at risk; held
        // (a break names it) it stays missed.
        assert_eq!(
            york_change(10, true, TIGHT).connections[1]
                .as_ref()
                .unwrap()
                .state,
            AtRisk
        );
        assert_eq!(held_state(10, true, TIGHT), (true, Missed));
        // 9 late: a minute to spare, past the margin: it has recovered.
        assert_eq!(held_state(9, true, TIGHT), (false, AtRisk));
        // B1 still there: tight or better ends the break, as before.
        assert_eq!(held_state(10, false, TIGHT), (false, AtRisk));
        assert_eq!(
            held_state(11, false, TIGHT),
            (false, ConnectionState::Tight)
        );
        // The switch off: nothing held, the judgement as it was.
        assert_eq!(
            held_state(10, true, ConnectionRules::default()),
            (false, AtRisk)
        );
        // Not a train, or no such leg: nothing to hold.
        let mut timings = york_change(10, true, TIGHT);
        assert!(!timings.hold_missed(0));
        assert!(!timings.hold_missed(7));
    }

    /// Delays read one after another, the break opening on `missed` and
    /// held by the hysteresis while it is open (the sweep's loop, without
    /// the database): how many breaks were opened.
    fn breaks_opened(delays: &[u32]) -> usize {
        let mut open = false;
        let mut opened = 0;
        for &delay in delays {
            let mut timings = york_change(delay, true, TIGHT);
            if open {
                timings.hold_missed(1);
            }
            let missed = timings.connections[1].as_ref().unwrap().state == ConnectionState::Missed;
            if missed && !open {
                opened += 1;
            }
            open = missed;
        }
        opened
    }

    #[test]
    fn a_one_minute_wobble_at_the_minimum_opens_one_break() {
        // The estimate wobbling between 4 and 5 minutes for the 5 needed.
        assert_eq!(breaks_opened(&[11, 10, 11, 10, 11, 10, 11]), 1);
        // Recovering takes a minute to spare; then going wrong again by two
        // minutes is a new break, as it should be.
        assert_eq!(breaks_opened(&[11, 10, 9, 10, 11]), 2);
        // Never missed: never opened.
        assert_eq!(breaks_opened(&[0, 9, 10, 9, 10]), 0);
    }
}
