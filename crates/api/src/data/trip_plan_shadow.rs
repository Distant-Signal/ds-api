//! Shadow comparison of the planner's station groups (DS-937):
//! `TRIP_PLAN_STATION_GROUPS=shadow`.
//!
//! The groups (`data::trip_planning::apply_station_groups`) change which
//! changes the planner offers, so before they are turned on for everyone the
//! owner wants to see how the plans differ on real requests. In `shadow` mode
//! the served plan is the `off` one, exactly as before. For a sampled
//! fraction of `/Trips/plan` requests (`TRIP_PLAN_STATION_GROUPS_SHADOW_SAMPLE`,
//! 0 to 1, default 0 so nothing runs) the route, after the response body is
//! built, hands a background task the request's search inputs. On the
//! request's path that costs a sampling decision, a few atomic reads and a
//! spawn; everything else, including the copy of the graph's interchange
//! data with the groups applied, happens in the task. The task plans the
//! same request twice on the same cached graph, once as served (groups off)
//! and once on that copy (groups on), and records how the two compare
//! ([`compare`]).
//!
//! What it never does: change, delay or fail the response (its result goes
//! nowhere but the metrics and logs), write anything (it reads the cached
//! graph and the in-memory groups; no database access at all), take a
//! permit from the planner's slots (it has its own gate, and only reads the
//! slots' free count to skip when real requests are busy), or record who
//! asked (see [`Sample`]).
//!
//! The gate ([`Settings::concurrency`]) is held by the blocking closure of
//! each search, so it is released only when the search ends. The time limit
//! ([`Settings::timeout`]) only stops the comparison waiting: a search that
//! is past it runs to completion (a blocking task cannot be cancelled),
//! counted as `timeout`, and the gate stays taken until it returns, so
//! comparisons never overlap beyond the cap.
//!
//! Both runs plan the timetable only (no live overlay, no leg details):
//! what differs between them is the groups and nothing else. Requests the
//! comparison does not cover are counted as skipped with the reason
//! ([`SkipReason`]).
//!
//! Metrics, each with the `distant_signal_` prefix:
//!
//! - `api_trip_plan_groups_shadow_total{outcome}`: one per finished
//!   comparison, `same`, `better`, `worse`, `different`, `error` or
//!   `timeout` ([`Outcome`]);
//! - `api_trip_plan_groups_shadow_skipped_total{reason}`: a sampled request
//!   that was not compared ([`SkipReason`]);
//! - `api_trip_plan_groups_shadow_seconds{mode="off"|"on"}`: the search's
//!   own time, each mode, from the same request on the same graph;
//! - `api_trip_plan_groups_shadow_ratio`: `on` time over `off` time;
//! - `api_trip_plan_groups_shadow_delta_minutes{outcome="better"|"worse"}`:
//!   how many minutes the best itinerary arrives earlier (arrive later) or,
//!   for an arrive-by request, leaves later (earlier);
//! - `api_trip_plan_groups_shadow_member_legs_total{scope="best"|"any"}`:
//!   comparisons whose `on` best itinerary (`best`) or any itinerary (`any`)
//!   calls at a member CRS (`SPL`, not `STP`) and is not one the `off` plan
//!   also has: new exposure to member legs.

use std::collections::HashSet;
use std::sync::LazyLock;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use crate::data::trip_planning_itinerary::{
    PlannedItinerary, PlannedLeg, SegmentResult, TimeBound,
};

/// The fraction of requests compared, 0 to 1; default 0.
pub const SAMPLE_ENV: &str = "TRIP_PLAN_STATION_GROUPS_SHADOW_SAMPLE";
/// How many comparisons run at once, 1 or 2; default 1.
pub const CONCURRENCY_ENV: &str = "TRIP_PLAN_STATION_GROUPS_SHADOW_CONCURRENCY";
/// A comparison's time limit, milliseconds; default 3000.
pub const TIMEOUT_MS_ENV: &str = "TRIP_PLAN_STATION_GROUPS_SHADOW_TIMEOUT_MS";

const DEFAULT_CONCURRENCY: usize = 1;
const MAX_CONCURRENCY: usize = 2;
const DEFAULT_TIMEOUT_MS: u64 = 3_000;
const MIN_TIMEOUT_MS: u64 = 100;
const MAX_TIMEOUT_MS: u64 = 10_000;

/// A log line of one outcome at most this often (seconds).
const LOG_EVERY_SECS: u64 = 60;

/// The shadow's settings.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Settings {
    /// The fraction of `/Trips/plan` requests compared; 0 compares none.
    pub sample: f64,
    pub concurrency: usize,
    pub timeout: Duration,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            sample: 0.0,
            concurrency: DEFAULT_CONCURRENCY,
            timeout: Duration::from_millis(DEFAULT_TIMEOUT_MS),
        }
    }
}

/// The value, or `fallback` for a missing one and for one that does
// not parse (warned).
fn value<T: std::str::FromStr>(name: &str, raw: Option<&str>, fallback: T) -> T {
    let Some(raw) = raw.map(str::trim).filter(|raw| !raw.is_empty()) else {
        return fallback;
    };
    raw.parse().unwrap_or_else(|_| {
        tracing::warn!(raw, "invalid {name}; using the default");
        fallback
    })
}

/// The fraction `raw` says, 0 to 1; 0 for a missing or bad one (warned).
pub(super) fn parse_sample(name: &str, raw: Option<&str>) -> f64 {
    let sample = value(name, raw, 0.0_f64);
    if sample.is_finite() {
        sample.clamp(0.0, 1.0)
    } else {
        0.0
    }
}

impl Settings {
    /// From the environment; a missing or bad value is the default (0 for
    /// the sample), with a warning for a bad one.
    #[must_use]
    pub fn from_env() -> Self {
        let get = |name: &str| std::env::var(name).ok();
        Self::parse(
            get(SAMPLE_ENV).as_deref(),
            get(CONCURRENCY_ENV).as_deref(),
            get(TIMEOUT_MS_ENV).as_deref(),
        )
    }

    fn parse(sample: Option<&str>, concurrency: Option<&str>, timeout_ms: Option<&str>) -> Self {
        let defaults = Self::default();
        Self {
            sample: parse_sample(SAMPLE_ENV, sample),
            concurrency: value(CONCURRENCY_ENV, concurrency, defaults.concurrency)
                .clamp(1, MAX_CONCURRENCY),
            timeout: Duration::from_millis(
                value(TIMEOUT_MS_ENV, timeout_ms, DEFAULT_TIMEOUT_MS)
                    .clamp(MIN_TIMEOUT_MS, MAX_TIMEOUT_MS),
            ),
        }
    }
}

/// The settings, read once.
pub fn settings() -> &'static Settings {
    static SETTINGS: LazyLock<Settings> = LazyLock::new(Settings::from_env);
    &SETTINGS
}

/// A gate admitting `concurrency` comparisons.
#[must_use]
pub fn make_gate(concurrency: usize) -> tokio::sync::Semaphore {
    tokio::sync::Semaphore::new(concurrency)
}

/// Bounds the comparisons running at once ([`Settings::concurrency`]). Its
/// permits are held by the searches' blocking closures, not the task.
pub fn gate() -> &'static tokio::sync::Semaphore {
    static GATE: LazyLock<tokio::sync::Semaphore> =
        LazyLock::new(|| make_gate(settings().concurrency));
    &GATE
}

/// A comparison starts only while the planner's slots (`trip_plan_slots`) have
/// at least this many free: all but one of `total`. The shadow takes none of
/// them; this is a load heuristic, read without a lock, so it is approximate
/// by design.
pub fn min_free_slots(total: usize) -> usize {
    total.saturating_sub(1).max(1)
}

/// Whether a request is sampled: `roll` is a uniform draw from `[0, 1)`.
/// A sample of 0 never is, whatever the roll.
#[must_use]
pub fn sampled(sample: f64, roll: f64) -> bool {
    sample > 0.0 && roll < sample
}

/// How a comparison came out, from the groups' point of view: `better` is
/// the groups' plan being better.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Outcome {
    /// The same best itinerary, and the same itineraries.
    Same,
    /// The groups find a journey, or an earlier arrival (a later departure
    /// for arrive-by), or the same time with fewer changes, or the same
    /// again with a later departure (an earlier arrival for arrive-by).
    Better,
    /// The groups lose a journey, or arrive later (leave earlier), or the
    /// same time with more changes, or the same again with an earlier
    /// departure (a later arrival for arrive-by). Some is correct by design:
    /// a 1 minute walk between members replaced by the boarded TIPLOC's
    /// change time.
    Worse,
    /// The same best time and changes, but a different set of itineraries.
    Different,
    /// One of the two plans failed.
    Error,
    /// The comparison ran out of time.
    Timeout,
}

impl Outcome {
    pub const ALL: [Outcome; 6] = [
        Self::Same,
        Self::Better,
        Self::Worse,
        Self::Different,
        Self::Error,
        Self::Timeout,
    ];

    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Same => "same",
            Self::Better => "better",
            Self::Worse => "worse",
            Self::Different => "different",
            Self::Error => "error",
            Self::Timeout => "timeout",
        }
    }
}

/// Why a sampled request was not compared.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SkipReason {
    /// The request has avoid lists, vias, waypoints, access ends, transit,
    /// an operator rule or filter, a `count` series or `acrossMidnight`:
    /// those searches carry state built from the graph's own interchange
    /// data, which the comparison does not rebuild.
    Unsupported,
    /// The station groups table is empty or was not read.
    NoGroups,
    /// [`Settings::concurrency`] comparisons are already running (or a
    /// timed out one's search has not returned).
    Busy,
    /// Fewer than [`min_free_slots`] planner slots are free: real
    /// requests are busy.
    Load,
}

impl SkipReason {
    pub const ALL: [SkipReason; 4] = [Self::Unsupported, Self::NoGroups, Self::Busy, Self::Load];

    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Unsupported => "unsupported",
            Self::NoGroups => "no_groups",
            Self::Busy => "busy",
            Self::Load => "load",
        }
    }
}

/// What a comparison found.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Comparison {
    pub outcome: Outcome,
    /// The best itinerary's time in each mode: its arrival (departure for
    /// arrive-by), minutes from service-day midnight; `None` for no journey.
    pub off_best: Option<u32>,
    pub on_best: Option<u32>,
    pub off_changes: Option<u32>,
    pub on_changes: Option<u32>,
    /// Minutes the groups' best is better (positive) or worse (negative)
    /// than the other's; 0 when equal or either has no journey.
    pub delta_minutes: i64,
    /// The `on` best itinerary calls at a member CRS and the `off` plan has
    /// no such itinerary.
    pub member_legs_in_best: bool,
    /// Any `on` itinerary does, likewise.
    pub member_legs_in_any: bool,
}

/// What decides between itineraries after the changes: for depart-after a
/// later departure (a shorter journey), for arrive-by an earlier arrival.
/// Lower is better.
fn tie(itinerary: &PlannedItinerary, bound: TimeBound) -> i64 {
    match bound {
        TimeBound::DepartAfter(_) => -i64::from(itinerary.departure_min),
        TimeBound::ArriveBy(_) => i64::from(itinerary.arrival_min),
    }
}

/// The best itinerary as `(time, changes, itinerary)`: lower time is
/// better, with the time as minutes of arrival, or, for arrive-by, the
/// negated departure; then fewer changes, then [`tie`].
fn best(
    itineraries: &[PlannedItinerary],
    bound: TimeBound,
) -> Option<(i64, u32, &PlannedItinerary)> {
    itineraries
        .iter()
        .map(|itinerary| {
            let time = match bound {
                TimeBound::DepartAfter(_) => i64::from(itinerary.arrival_min),
                TimeBound::ArriveBy(_) => -i64::from(itinerary.departure_min),
            };
            (time, itinerary.change_count, itinerary)
        })
        .min_by_key(|(time, changes, itinerary)| (*time, *changes, tie(itinerary, bound)))
}

/// An itinerary's legs as text, to tell two sets of itineraries apart.
fn signature(itinerary: &PlannedItinerary) -> String {
    itinerary
        .legs
        .iter()
        .map(|leg| match leg {
            PlannedLeg::Train {
                train_uid,
                origin_crs,
                destination_crs,
                scheduled_departure,
                scheduled_arrival,
                ..
            } => format!(
                "T {train_uid} {} {} {scheduled_departure} {scheduled_arrival}",
                origin_crs.as_deref().unwrap_or("-"),
                destination_crs.as_deref().unwrap_or("-"),
            ),
            PlannedLeg::Transfer {
                mode,
                origin_crs,
                destination_crs,
                minutes,
                ..
            } => format!(
                "X {mode} {} {} {minutes}",
                origin_crs.as_deref().unwrap_or("-"),
                destination_crs.as_deref().unwrap_or("-"),
            ),
        })
        .collect::<Vec<_>>()
        .join("|")
}

fn signatures(itineraries: &[PlannedItinerary]) -> HashSet<String> {
    itineraries.iter().map(signature).collect()
}

/// Whether `itinerary` has a train leg that calls at a member CRS, per
/// `is_member`.
fn uses_member(itinerary: &PlannedItinerary, is_member: &dyn Fn(&str) -> bool) -> bool {
    itinerary.legs.iter().any(|leg| match leg {
        PlannedLeg::Train {
            origin_crs,
            destination_crs,
            ..
        } => [origin_crs, destination_crs]
            .into_iter()
            .flatten()
            .any(|crs| is_member(crs)),
        PlannedLeg::Transfer { .. } => false,
    })
}

/// The itineraries of a plan's first segment (a compared request has no
/// waypoints, so only one).
fn first_segment(segments: &[SegmentResult]) -> &[PlannedItinerary] {
    segments
        .first()
        .map_or(&[], |segment| segment.itineraries.as_slice())
}

/// Compares the plan as served (`off`) with the groups' (`on`) for one
/// request. `is_member` says whether a CRS is a group's member (not its
/// public CRS).
#[must_use]
pub fn compare(
    off: &[SegmentResult],
    on: &[SegmentResult],
    bound: TimeBound,
    is_member: &dyn Fn(&str) -> bool,
) -> Comparison {
    let (off, on) = (first_segment(off), first_segment(on));
    let (off_best, on_best) = (best(off, bound), best(on, bound));
    let shown = |best: &Option<(i64, u32, &PlannedItinerary)>| {
        best.map(|(time, _, itinerary)| match bound {
            TimeBound::DepartAfter(_) => u32::try_from(time).unwrap_or_default(),
            TimeBound::ArriveBy(_) => itinerary.departure_min,
        })
    };
    // New exposure only: an itinerary the `off` plan has too is no change.
    let off_signatures = signatures(off);
    let new_member_leg = |itinerary: &PlannedItinerary| {
        uses_member(itinerary, is_member) && !off_signatures.contains(&signature(itinerary))
    };
    let member_legs_in_best = on_best
        .as_ref()
        .is_some_and(|(_, _, itinerary)| new_member_leg(itinerary));
    let member_legs_in_any = on.iter().any(new_member_leg);
    let (outcome, delta_minutes) = match (&off_best, &on_best) {
        (None, None) => (Outcome::Same, 0),
        (None, Some(_)) => (Outcome::Better, 0),
        (Some(_), None) => (Outcome::Worse, 0),
        (Some((off_time, off_changes, off_it)), Some((on_time, on_changes, on_it))) => {
            use std::cmp::Ordering::{Equal, Greater, Less};
            match (
                on_time.cmp(off_time),
                on_changes.cmp(off_changes),
                tie(on_it, bound).cmp(&tie(off_it, bound)),
            ) {
                (Less, ..) => (Outcome::Better, off_time - on_time),
                (Greater, ..) => (Outcome::Worse, off_time - on_time),
                (_, Less, _) | (Equal, Equal, Less) => (Outcome::Better, 0),
                (_, Greater, _) | (Equal, Equal, Greater) => (Outcome::Worse, 0),
                _ if off_signatures == signatures(on) => (Outcome::Same, 0),
                _ => (Outcome::Different, 0),
            }
        }
    };
    Comparison {
        outcome,
        off_best: shown(&off_best),
        on_best: shown(&on_best),
        off_changes: off_best.as_ref().map(|(_, changes, _)| *changes),
        on_changes: on_best.as_ref().map(|(_, changes, _)| *changes),
        delta_minutes,
        member_legs_in_best,
        member_legs_in_any,
    }
}

/// What a sampled comparison keeps of its request: the two stations as the
/// caller asked (public codes) and whether it was `departAfter` or
/// `arriveBy`. Never who asked, and no time: the shadow has no user, token
/// or address in reach. It is logged only when a station asked about is in a
/// group (`in_group`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Sample {
    pub origin: String,
    pub destination: String,
    /// `departAfter` or `arriveBy`.
    pub bound: &'static str,
    /// The origin or the destination is in a station group (public or
    /// member): the only requests whose stations a log line names.
    pub in_group: bool,
}

impl Sample {
    #[must_use]
    pub fn new(origin: &str, destination: &str, bound: TimeBound, in_group: bool) -> Self {
        Self {
            origin: origin.to_string(),
            destination: destination.to_string(),
            bound: match bound {
                TimeBound::DepartAfter(_) => "departAfter",
                TimeBound::ArriveBy(_) => "arriveBy",
            },
            in_group,
        }
    }
}

/// `HH:MM` of a time in minutes from service-day midnight, with `+Nd` for
/// the days past it (`01:05+1d`); `none` for no journey.
fn clock(minutes: Option<u32>) -> String {
    minutes.map_or_else(
        || "none".to_string(),
        |minutes| {
            let (days, of_day) = (minutes / 1440, minutes % 1440);
            let days = if days == 0 {
                String::new()
            } else {
                format!("+{days}d")
            };
            format!("{:02}:{:02}{days}", of_day / 60, of_day % 60)
        },
    )
}

/// Whether a log line may go out now: at most one per `every` seconds per
/// `last` (the Unix second of the last one, 0 for none).
fn allow_log(last: &AtomicU64, now: u64, every: u64) -> bool {
    let before = last.load(Ordering::Relaxed);
    if before != 0 && now.saturating_sub(before) < every {
        return false;
    }
    last.compare_exchange(before, now, Ordering::Relaxed, Ordering::Relaxed)
        .is_ok()
}

fn log_slot(outcome: Outcome) -> &'static AtomicU64 {
    static SLOTS: [AtomicU64; 6] = [const { AtomicU64::new(0) }; 6];
    &SLOTS[Outcome::ALL
        .iter()
        .position(|candidate| *candidate == outcome)
        .unwrap_or(0)]
}

fn unix_now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_secs())
}

fn name(suffix: &str) -> String {
    ds_runtime::metrics::metric_name(&format!("api_trip_plan_groups_shadow_{suffix}"))
}

/// Every series at 0, so a rate over them sees the first increment.
pub fn register_metrics() {
    for outcome in Outcome::ALL {
        metrics::counter!(name("total"), "outcome" => outcome.label()).increment(0);
    }
    for reason in SkipReason::ALL {
        metrics::counter!(name("skipped_total"), "reason" => reason.label()).increment(0);
    }
    for scope in ["best", "any"] {
        metrics::counter!(name("member_legs_total"), "scope" => scope).increment(0);
    }
}

/// Counts a sampled request that was not compared.
pub fn record_skip(reason: SkipReason) {
    metrics::counter!(name("skipped_total"), "reason" => reason.label()).increment(1);
}

/// How long each plan took, when both did.
#[derive(Debug, Clone, Copy)]
pub struct Timings {
    pub off: Duration,
    pub on: Duration,
}

/// Records a finished comparison: the metrics and, for a request with a
/// station in a group, at most one log line a minute per outcome other than
/// `same`, with the [`Sample`] and the two best times.
pub fn record(sample: &Sample, comparison: &Comparison, timings: Option<Timings>) {
    let outcome = comparison.outcome;
    metrics::counter!(name("total"), "outcome" => outcome.label()).increment(1);
    if let Some(timings) = timings {
        metrics::histogram!(name("seconds"), "mode" => "off").record(timings.off.as_secs_f64());
        metrics::histogram!(name("seconds"), "mode" => "on").record(timings.on.as_secs_f64());
        if !timings.off.is_zero() {
            metrics::histogram!(name("ratio"))
                .record(timings.on.as_secs_f64() / timings.off.as_secs_f64());
        }
    }
    if matches!(outcome, Outcome::Better | Outcome::Worse) && comparison.delta_minutes != 0 {
        metrics::histogram!(name("delta_minutes"), "outcome" => outcome.label()).record(f64::from(
            u32::try_from(comparison.delta_minutes.unsigned_abs()).unwrap_or(u32::MAX),
        ));
    }
    if comparison.member_legs_in_best {
        metrics::counter!(name("member_legs_total"), "scope" => "best").increment(1);
    }
    if comparison.member_legs_in_any {
        metrics::counter!(name("member_legs_total"), "scope" => "any").increment(1);
    }
    if sample.in_group
        && outcome != Outcome::Same
        && allow_log(log_slot(outcome), unix_now(), LOG_EVERY_SECS)
    {
        tracing::info!(
            outcome = outcome.label(),
            origin = %sample.origin,
            destination = %sample.destination,
            bound = sample.bound,
            off_best = %clock(comparison.off_best),
            on_best = %clock(comparison.on_best),
            off_changes = ?comparison.off_changes,
            on_changes = ?comparison.on_changes,
            member_legs = comparison.member_legs_in_best,
            "trip plan station groups shadow differs"
        );
    }
}

/// Records a comparison that failed or ran out of time.
pub fn record_failure(sample: &Sample, outcome: Outcome) {
    debug_assert!(matches!(outcome, Outcome::Error | Outcome::Timeout));
    metrics::counter!(name("total"), "outcome" => outcome.label()).increment(1);
    if sample.in_group && allow_log(log_slot(outcome), unix_now(), LOG_EVERY_SECS) {
        tracing::info!(
            outcome = outcome.label(),
            origin = %sample.origin,
            destination = %sample.destination,
            bound = sample.bound,
            "trip plan station groups shadow did not finish"
        );
    }
}

/// One plan: its itineraries or why it failed, and how long it took.
pub type Planned = (Result<Vec<SegmentResult>, String>, Duration);

/// Runs the two plans one after the other under the settings' time limit and
/// compares them. `plan_off` is the plan as served and `plan_on` the groups'
/// one; each is called once, after the one before has finished. Never
/// panics on a failed plan and never fails: the result is `Ok` with a
/// finished comparison and both timings, or the outcome (`Error`,
/// `Timeout`) that stands in for one.
pub async fn run<Off, OffFut, On, OnFut>(
    timeout: Duration,
    bound: TimeBound,
    is_member: &(dyn Fn(&str) -> bool + Sync),
    plan_off: Off,
    plan_on: On,
) -> Result<(Comparison, Timings), Outcome>
where
    Off: FnOnce() -> OffFut,
    OffFut: Future<Output = Planned>,
    On: FnOnce() -> OnFut,
    OnFut: Future<Output = Planned>,
{
    let both = async {
        let off = plan_off().await;
        let on = plan_on().await;
        (off, on)
    };
    let Ok(((off, off_time), (on, on_time))) = tokio::time::timeout(timeout, both).await else {
        return Err(Outcome::Timeout);
    };
    match (off, on) {
        (Ok(off), Ok(on)) => Ok((
            compare(&off, &on, bound, is_member),
            Timings {
                off: off_time,
                on: on_time,
            },
        )),
        _ => Err(Outcome::Error),
    }
}

/// The planner fixtures and the comparison's classification, on the
/// St Pancras, Paddington and Reading network of
/// `trip_planning::station_group_tests`.
#[cfg(test)]
pub(crate) mod tests {
    use std::collections::HashMap;

    use chrono::NaiveDate;
    use ds_store::station_groups::StationGroups;
    use schedule_query::{Connection, FixedLink, InterchangeData};

    use super::*;
    use crate::data::trip_planning::apply_station_groups;
    use crate::data::trip_planning_itinerary::{
        AvoidLists, SegmentSearch, TripPlanInput, plan_trip,
    };

    pub(crate) fn date() -> NaiveDate {
        NaiveDate::from_ymd_opt(2026, 12, 1).unwrap()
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

    fn walk(to_crs: &str, minutes: i32) -> FixedLink {
        FixedLink {
            only_without: schedule_query::OperatorId::UNKNOWN,
            operator: schedule_query::OperatorId::UNKNOWN,
            mode: "WALK".to_string(),
            to_crs: to_crs.to_string(),
            minutes,
            valid_from: "0000".to_string(),
            valid_to: "2359".to_string(),
            days_mask: "1111111".to_string(),
        }
    }

    pub(crate) fn groups() -> StationGroups {
        StationGroups::from_rows([
            ("STP", "STP", "public"),
            ("STP", "SPL", "member"),
            ("STP", "SPX", "member"),
            ("PAD", "PAD", "public"),
            ("PAD", "PDX", "member"),
            ("RDG", "RDG", "public"),
            ("RDG", "RDZ", "member"),
        ])
        .unwrap()
    }

    /// The groups-off interchange data.
    pub(crate) fn base() -> InterchangeData {
        let stations = [
            ("STPX", "STP", 15),
            ("STPXBOX", "SPL", 15),
            ("STPANCI", "SPX", 35),
            ("BEDFCMD", "BDM", 5),
            ("LEICSTR", "LEI", 5),
            ("GATWICK", "GTW", 5),
            ("PARIS", "PAR", 5),
            ("PADTON", "PAD", 15),
            ("PADTLL", "PDX", 15),
            ("ABWDXR", "ABW", 5),
            ("SWANSEA", "SWA", 5),
            ("READIN4A", "RDG", 7),
            ("READIN4B", "RDZ", 7),
            ("SLOUGH", "SLO", 5),
            ("OXFD", "OXF", 5),
        ];
        let mut crs_to_tiplocs: HashMap<String, Vec<String>> = HashMap::new();
        for (tiploc, crs, _) in stations {
            crs_to_tiplocs
                .entry(crs.to_string())
                .or_default()
                .push(tiploc.to_string());
        }
        InterchangeData {
            station_of_crs: HashMap::new(),
            modal_change: schedule_query::ModalChangeBuffer::default(),
            change_time_by_tiploc: stations
                .iter()
                .map(|(t, _, minutes)| ((*t).to_string(), *minutes))
                .collect(),
            tiploc_to_crs: stations
                .iter()
                .map(|(t, c, _)| ((*t).to_string(), (*c).to_string()))
                .collect(),
            crs_to_tiplocs,
            // The Eurostar platforms' one minute walk to St Pancras, which
            // the groups replace with the boarded TIPLOC's change time.
            fixed_links_from_crs: HashMap::from([("SPX".to_string(), vec![walk("STP", 1)])]),
        }
    }

    pub(crate) fn grouped() -> InterchangeData {
        let mut data = base();
        apply_station_groups(&mut data, &groups());
        data.sort_fixed_links();
        data
    }

    pub(crate) fn network() -> Vec<Connection> {
        let mut connections = vec![
            // Thameslink in, main line out of STPX (15 minutes needed).
            conn("TL1", "BEDFCMD", "STPXBOX", 480, 540),
            conn("EM1", "STPX", "LEICSTR", 555, 620),
            // Out of the Thameslink platforms.
            conn("TL2", "STPXBOX", "GATWICK", 600, 650),
            // Eurostar in at the international platforms, main line out:
            // the walk (1 minute, groups off) is the only way, and 15
            // minutes at STPX with the groups on.
            conn("EU0", "PARIS", "STPANCI", 480, 540),
            conn("EM2", "STPX", "LEICSTR", 545, 610),
            // Elizabeth line in, GWR out, at Paddington.
            conn("EL1", "ABWDXR", "PADTLL", 480, 540),
            conn("GW1", "PADTON", "SWANSEA", 555, 651),
            // Reading 4A in, 4B out.
            conn("R1", "SLOUGH", "READIN4A", 480, 540),
            conn("R2", "READIN4B", "OXFD", 547, 571),
            // A journey no group touches.
            conn("D1", "SLOUGH", "OXFD", 500, 560),
        ];
        connections.sort_by_key(|c| c.departure_min);
        connections
    }

    /// The first segment's itineraries.
    pub(crate) fn plan(
        data: &InterchangeData,
        from: &str,
        to: &str,
        bound: TimeBound,
    ) -> Vec<SegmentResult> {
        let connections = network();
        let avoid = AvoidLists::default();
        plan_trip(&TripPlanInput {
            search: SegmentSearch {
                series: None,
                count: None,
                connections: &connections,
                interchange: data,
                date: date(),
                results: "fastest",
                max_changes: 4,
                overlay: None,
                restrictions: None,
                alternatives: false,
                prefer: None,
            },
            passes: None,
            avoid: &avoid,
            origin_crs: from,
            waypoints: &[],
            waypoint_codes: None,
            destination_crs: to,
            vias: &[],
            via_search: None,
            time: bound,
        })
        .unwrap()
    }

    fn member_of(data: &InterchangeData) -> impl Fn(&str) -> bool + '_ {
        |crs| data.station_of_crs.get(crs).is_some_and(|s| s != crs)
    }

    fn depart(minutes: u32) -> TimeBound {
        TimeBound::DepartAfter(minutes)
    }

    /// Plans `from` to `to` without and with the groups and compares.
    fn both(
        from: &str,
        to: &str,
        bound: TimeBound,
    ) -> (Comparison, Vec<SegmentResult>, Vec<SegmentResult>) {
        let (off, on) = (base(), grouped());
        let off_plan = plan(&off, from, to, bound);
        let on_plan = plan(&on, from, to, bound);
        let comparison = compare(&off_plan, &on_plan, bound, &member_of(&on));
        (comparison, off_plan, on_plan)
    }

    #[test]
    fn a_comparison_needs_all_but_one_slot_free() {
        assert_eq!([1, 2, 4, 6].map(min_free_slots), [1, 1, 3, 5]);
    }

    #[test]
    fn thameslink_to_the_main_line_is_a_journey_only_with_the_groups() {
        // St Pancras (the public CRS) to Gatwick: the Thameslink platforms
        // are only in `STP` with the groups on.
        let (found, off, on) = both("STP", "GTW", depart(540));
        assert!(first_segment(&off).is_empty());
        assert_eq!(first_segment(&on).len(), 1);
        assert_eq!(found.outcome, Outcome::Better);
        assert_eq!(found.off_best, None);
        assert_eq!(found.on_best, Some(650));
        // The train calls at `SPL`, a member.
        assert!(found.member_legs_in_best && found.member_legs_in_any);
        // Bedford to Leicester: Thameslink in, main line out, 15 minutes.
        let (found, ..) = both("BDM", "LEI", depart(470));
        assert_eq!(found.outcome, Outcome::Better);
        assert_eq!(found.on_best, Some(620));
        assert_eq!(found.on_changes, Some(1));
    }

    #[test]
    fn the_elizabeth_line_to_the_great_western_at_paddington() {
        let (found, ..) = both("ABW", "SWA", depart(470));
        assert_eq!(found.outcome, Outcome::Better);
        assert_eq!(found.off_best, None);
        assert_eq!(found.on_best, Some(651));
        assert!(found.member_legs_in_best);
    }

    #[test]
    fn reading_platform_groups_and_an_arrive_by_request() {
        let (found, ..) = both("SLO", "OXF", depart(470));
        // The direct train D1 (560) beats the Reading change (571): the
        // groups add a worse itinerary, not a better best, with no member
        // leg in the best one.
        assert_eq!(found.outcome, Outcome::Same);
        assert_eq!(found.on_best, Some(560));
        assert!(!found.member_legs_in_best);
        // Arrive by: Bedford to Leicester by 11:00 (660).
        let (found, off, on) = both("BDM", "LEI", TimeBound::ArriveBy(660));
        assert!(first_segment(&off).is_empty());
        assert_eq!(first_segment(&on).len(), 1);
        assert_eq!(found.outcome, Outcome::Better);
        // The arrive-by best is the departure.
        assert_eq!(found.on_best, Some(480));
    }

    #[test]
    fn a_request_no_group_touches_is_the_same() {
        let (found, ..) = both("SLO", "OXF", depart(490));
        assert_eq!(found.outcome, Outcome::Same);
        assert_eq!(found.delta_minutes, 0);
        // Nothing to find in either.
        let (found, ..) = both("SWA", "BDM", depart(0));
        assert_eq!(found.outcome, Outcome::Same);
        assert_eq!((found.off_best, found.on_best), (None, None));
    }

    /// The Eurostar change: off, the 1 minute walk from the international
    /// platforms does not connect to a main-line train; with the groups the
    /// change is the boarded TIPLOC's 15 minutes after the arrival, so
    /// the 09:15 train (not the 09:05 one) is the first catchable.
    #[test]
    fn a_eurostar_change_inside_st_pancras_is_found_with_its_own_change_time() {
        let (found, off, _) = both("PAR", "LEI", depart(470));
        assert!(first_segment(&off).is_empty());
        assert_eq!(found.outcome, Outcome::Better);
        assert_eq!(found.on_best, Some(620));
        assert_eq!(found.on_changes, Some(1));
        // The Eurostar platforms are a member CRS.
        assert!(found.member_legs_in_best);
    }

    #[test]
    fn the_better_and_the_worse_swap_when_the_plans_do() {
        let (off, on) = (base(), grouped());
        let bound = depart(470);
        let (without, with) = (
            plan(&off, "ABW", "SWA", bound),
            plan(&on, "ABW", "SWA", bound),
        );
        // The groups' plan as the baseline: the plan without them is worse.
        let swapped = compare(&with, &without, bound, &member_of(&on));
        assert_eq!(swapped.outcome, Outcome::Worse);
        assert_eq!((swapped.off_best, swapped.on_best), (Some(651), None));
    }

    #[test]
    fn the_same_time_with_other_itineraries_is_different_and_fewer_changes_is_better() {
        let bound = depart(470);
        let on = grouped();
        let plain = plan(&on, "SLO", "OXF", bound);
        // A second itinerary at the best time, by another train.
        let mut other = plain.clone();
        if let Some(PlannedLeg::Train { train_uid, .. }) = other[0].itineraries[0].legs.first_mut()
        {
            *train_uid = "OTHER".to_string();
        }
        let mut more = plain.clone();
        more[0].itineraries.push(other[0].itineraries[0].clone());
        let found = compare(&plain, &more, bound, &member_of(&on));
        assert_eq!(found.outcome, Outcome::Different);
        // The same best with a change fewer.
        let mut fewer = plain.clone();
        fewer[0].itineraries[0].change_count = 0;
        let mut changing = plain.clone();
        changing[0].itineraries[0].change_count = 1;
        assert_eq!(
            compare(&changing, &fewer, bound, &member_of(&on)).outcome,
            Outcome::Better
        );
        assert_eq!(
            compare(&fewer, &changing, bound, &member_of(&on)).outcome,
            Outcome::Worse
        );
    }

    #[test]
    fn a_sample_keeps_stations_and_the_direction_and_no_time() {
        let sample = Sample::new(
            "STP",
            "GTW",
            TimeBound::DepartAfter(1440 + 8 * 60 + 47),
            true,
        );
        assert_eq!(sample.bound, "departAfter");
        assert!(sample.in_group);
        let sample = Sample::new("STP", "GTW", TimeBound::ArriveBy(17 * 60 + 5), false);
        assert_eq!(sample.bound, "arriveBy");
        assert!(!sample.in_group);
        // A time past midnight keeps its day.
        assert_eq!(clock(Some(1440 + 65)), "01:05+1d");
        assert_eq!(clock(Some(9 * 60 + 5)), "09:05");
        assert_eq!(clock(None), "none");
    }

    #[test]
    fn settings_default_to_no_sampling_and_clamp() {
        let defaults = Settings::default();
        assert_eq!(defaults.sample.to_bits(), 0.0_f64.to_bits());
        assert_eq!(Settings::parse(None, None, None), defaults);
        assert_eq!(Settings::parse(Some(""), Some(" "), Some("")), defaults);
        let set = Settings::parse(Some("0.02"), Some("2"), Some("1500"));
        assert_eq!(set.sample.to_bits(), 0.02_f64.to_bits());
        assert_eq!(set.concurrency, 2);
        assert_eq!(set.timeout, Duration::from_millis(1500));
        let set = Settings::parse(Some("7"), Some("9"), Some("1"));
        assert_eq!(set.sample.to_bits(), 1.0_f64.to_bits());
        assert_eq!(set.concurrency, MAX_CONCURRENCY);
        assert_eq!(set.timeout, Duration::from_millis(MIN_TIMEOUT_MS));
        // Bad values are the defaults, and a negative sample is none.
        assert_eq!(
            Settings::parse(Some("lots"), Some("-1"), Some("soon")),
            defaults
        );
        assert_eq!(Settings::parse(Some("-1"), None, None), defaults);
        assert_eq!(Settings::parse(Some("NaN"), None, None), defaults);
    }

    #[test]
    fn sampling_zero_never_samples_and_one_always_does() {
        for roll in [0.0, 0.01, 0.5, 0.999_999] {
            assert!(!sampled(0.0, roll));
            assert!(sampled(1.0, roll));
        }
        assert!(sampled(0.02, 0.019));
        assert!(!sampled(0.02, 0.02));
    }

    #[test]
    fn a_log_line_is_rate_limited() {
        let last = AtomicU64::new(0);
        assert!(allow_log(&last, 1000, 60));
        assert!(!allow_log(&last, 1030, 60));
        assert!(allow_log(&last, 1060, 60));
    }

    #[test]
    fn the_gate_admits_the_configured_number() {
        // A local gate: the global one follows the environment.
        let gate = make_gate(2);
        let (one, two) = (gate.try_acquire().unwrap(), gate.try_acquire().unwrap());
        assert!(gate.try_acquire().is_err());
        drop(one);
        assert!(gate.try_acquire().is_ok());
        drop(two);
        assert_eq!(
            make_gate(Settings::default().concurrency).available_permits(),
            1
        );
    }

    /// With the same time and changes, the later departure is better for
    /// depart-after and the earlier arrival for arrive-by.
    #[test]
    fn the_same_arrival_and_changes_with_a_later_departure_is_better() {
        let on = grouped();
        let plain = plan(&on, "SLO", "OXF", depart(470));
        let mut later = plain.clone();
        later[0].itineraries[0].departure_min += 5;
        let mut earlier = plain.clone();
        earlier[0].itineraries[0].departure_min -= 5;
        let is_member = member_of(&on);
        assert_eq!(
            compare(&earlier, &later, depart(470), &is_member).outcome,
            Outcome::Better
        );
        assert_eq!(
            compare(&later, &earlier, depart(470), &is_member).outcome,
            Outcome::Worse
        );
        // Arrive-by: the same departure, an earlier arrival is better.
        let by = TimeBound::ArriveBy(700);
        let mut sooner = plain.clone();
        sooner[0].itineraries[0].arrival_min -= 5;
        let mut later_in = plain.clone();
        later_in[0].itineraries[0].arrival_min += 5;
        assert_eq!(
            compare(&later_in, &sooner, by, &is_member).outcome,
            Outcome::Better
        );
        assert_eq!(
            compare(&sooner, &later_in, by, &is_member).outcome,
            Outcome::Worse
        );
        assert_eq!(
            compare(&plain, &plain, by, &is_member).outcome,
            Outcome::Same
        );
    }

    /// A member leg both plans have is not new exposure.
    #[test]
    fn member_legs_count_only_when_the_off_plan_lacks_them() {
        // From the member itself: both plans ride the Thameslink train.
        let (found, off, on) = both("SPL", "GTW", depart(540));
        assert_eq!(first_segment(&off).len(), 1);
        assert_eq!(first_segment(&on).len(), 1);
        assert_eq!(found.outcome, Outcome::Same);
        assert!(!found.member_legs_in_best && !found.member_legs_in_any);
        // From the public CRS only the groups' plan has it.
        let (found, ..) = both("STP", "GTW", depart(540));
        assert!(found.member_legs_in_best && found.member_legs_in_any);
    }

    /// A timed out comparison's search is still running: its blocking
    /// closure holds the gate until it returns, so a second comparison is
    /// refused (`busy`) until then.
    #[tokio::test]
    async fn a_timed_out_comparison_holds_the_gate_until_its_search_returns() {
        let gate: &'static tokio::sync::Semaphore = Box::leak(Box::new(make_gate(1)));
        let permit = std::sync::Arc::new(gate.try_acquire().unwrap());
        let on = grouped();
        let (release, wait) = std::sync::mpsc::channel::<()>();
        let result = run(
            Duration::from_millis(100),
            depart(470),
            &member_of(&on),
            || async move {
                // The shape of a search: the blocking closure owns the permit.
                let held = permit.clone();
                drop(permit);
                tokio::task::spawn_blocking(move || {
                    let _held = held;
                    wait.recv().ok();
                    (Ok(Vec::new()), Duration::ZERO)
                })
                .await
                .unwrap()
            },
            || async { ok_plan(Vec::new()) },
        )
        .await;
        assert_eq!(result.unwrap_err(), Outcome::Timeout);
        // Timed out and the future dropped, yet the search has not returned.
        assert_eq!(gate.available_permits(), 0);
        assert!(gate.try_acquire().is_err());
        release.send(()).unwrap();
        for _ in 0..100 {
            if gate.available_permits() == 1 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert_eq!(gate.available_permits(), 1);
    }

    fn ok_plan(segments: Vec<SegmentResult>) -> Planned {
        (Ok(segments), Duration::from_millis(5))
    }

    #[tokio::test]
    async fn a_failed_plan_is_an_error_outcome_not_a_failure() {
        let on = grouped();
        let bound = depart(470);
        let planned = plan(&on, "SLO", "OXF", bound);
        let result = run(
            Duration::from_secs(1),
            bound,
            &member_of(&on),
            || async { (Err("boom".to_string()), Duration::ZERO) },
            || async { ok_plan(planned) },
        )
        .await;
        assert_eq!(result.unwrap_err(), Outcome::Error);
    }

    #[tokio::test]
    async fn a_comparison_that_runs_out_of_time_is_a_timeout() {
        let on = grouped();
        let result = run(
            Duration::from_millis(100),
            depart(470),
            &member_of(&on),
            || async {
                tokio::time::sleep(Duration::from_secs(30)).await;
                ok_plan(Vec::new())
            },
            || async { ok_plan(Vec::new()) },
        )
        .await;
        assert_eq!(result.unwrap_err(), Outcome::Timeout);
    }

    #[tokio::test]
    async fn two_finished_plans_come_out_compared_with_both_timings() {
        let (off, on) = (base(), grouped());
        let bound = depart(470);
        let (without, with) = (
            plan(&off, "ABW", "SWA", bound),
            plan(&on, "ABW", "SWA", bound),
        );
        let (found, timings) = run(
            Duration::from_secs(1),
            bound,
            &member_of(&on),
            || async { ok_plan(without) },
            || async { ok_plan(with) },
        )
        .await
        .unwrap();
        assert_eq!(found.outcome, Outcome::Better);
        assert_eq!(timings.off, Duration::from_millis(5));
    }
}
