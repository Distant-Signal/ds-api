//! What each train of a changed journey really did, kept with the journey
//! (DS-1373, `journey_train_records`). docs/journey-history.md is the
//! overview.
//!
//! `journey_revisions` keeps every version of a plan. What happened to its
//! trains is in the shared train tables, which have their own retention, so
//! one row here is one train of one journey: its times, forecasts, platforms
//! and cancellation, read from those tables until the train is over and then
//! left alone.
//!
//! **Which trains.** Every train in any version of a journey that has an
//! earlier version, the current plan's too. A journey never changed on the
//! day has none: its plan is the only one, and the live rows are held for as
//! long as the journey is.
//!
//! **The train, not the leg.** A row is found by a leg's `trains_id` alone. A
//! night train's leg can be dated the day after its train, when the same train
//! number runs again, so a leg's date would name the wrong run.
//!
//! **Station boards are never read here.** Their licence allows 300 days and a
//! row can live longer. `trains.platform`, `planned_platform` and
//! `skipped_stations` can come from a board, so they are not read either:
//! platforms are Darwin's own.
//!
//! **Switched off by default** ([`SINCE_ENV`]). Off, no row is written. The
//! ones already there are still served, exported and deleted.

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicI64, Ordering};

use anyhow::Context;
use chrono::{DateTime, NaiveDate, Utc};
use ds_store::backlog::reasons::{self, StoredReasons};
use ds_store::darwin::DarwinCall;
use ds_store::trains::cancellation;
use ds_store::trains::types::{RawCallingPoint, StopStatus, tiploc_key};
use serde::{Deserialize, Serialize};
use sqlx::PgPool;

use crate::data::journey::{self, JourneyStop, JourneyStopsRequest};
use crate::data::journey_revisions::Revision;
use crate::data::live_stops::{self, LiveStopFallbacks, ScheduleSource};
use crate::data::pushport_platform::find_call;
use crate::data::queries::{self, MovementEventRow};
use crate::data::trip_plan_darwin::instant_near;

/// Turns the writing of records on, and says since when (chart
/// `api.journeyTrainRecords.since`): an RFC 3339 instant, or unset for off. A
/// change made before it is `rebuilt`, not `recorded`, so it is set to the
/// moment the feature goes live and then stays as it is.
pub const SINCE_ENV: &str = "JOURNEY_TRAIN_RECORDS_SINCE";

/// Records still `following` more than [`OVERDUE_DAYS`] after their train's
/// date. Every train is over by then, so it should be 0.
pub const OVERDUE_METRIC: &str = "api_journey_train_records_overdue";

const OVERDUE_DAYS: u64 = 3;

/// The version of [`TrainRecord`] this release writes.
const VERSION: i32 = 1;

/// Trains read per batch, and batches per pass; the rest wait for the next.
const BATCH: i64 = 200;
const MAX_BATCHES: usize = 50;

/// How long after a train's last booked call a late report is waited for, as
/// `leg_outcomes` does.
const LATE_REPORTS: chrono::Duration = chrono::Duration::hours(3);

const OFF: i64 = i64::MIN;

/// [`SINCE_ENV`] in microseconds, or [`OFF`].
static SINCE: AtomicI64 = AtomicI64::new(OFF);

/// [`SINCE_ENV`]'s value: `None` (unset) or blank is off.
pub fn parse_since(raw: Option<&str>) -> anyhow::Result<Option<DateTime<Utc>>> {
    let Some(raw) = raw.map(str::trim).filter(|raw| !raw.is_empty()) else {
        return Ok(None);
    };
    let since = DateTime::parse_from_rfc3339(raw).with_context(|| {
        format!("{SINCE_ENV} must be a time such as 2027-01-08T12:00:00Z, not {raw:?}")
    })?;
    Ok(Some(since.with_timezone(&Utc)))
}

/// Reads [`SINCE_ENV`] once, at startup, and keeps it for [`since`]. Anything
/// but a time is an error: read as off, it would lose what it should record.
pub fn init_from_env() -> anyhow::Result<Option<DateTime<Utc>>> {
    let since = parse_since(std::env::var(SINCE_ENV).ok().as_deref())?;
    set(since);
    Ok(since)
}

fn set(since: Option<DateTime<Utc>>) {
    SINCE.store(
        since.map_or(OFF, |since| since.timestamp_micros()),
        Ordering::Relaxed,
    );
}

/// Since when records are written; `None` while they are not.
pub fn since() -> Option<DateTime<Utc>> {
    match SINCE.load(Ordering::Relaxed) {
        OFF => None,
        since => DateTime::from_timestamp_micros(since),
    }
}

#[cfg(test)]
pub(crate) fn set_for_tests(since: Option<DateTime<Utc>>) {
    set(since);
}

// --------------------------------------------------------------------------
// The record
// --------------------------------------------------------------------------

/// Where an actual time came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ts_rs::TS)]
#[serde(rename_all = "camelCase")]
pub enum ActualSource {
    /// Network Rail's train movements.
    Trust,
    /// Darwin, where Network Rail reported none.
    Darwin,
}

/// One stop of a recorded train. A place it only passes is left out. Every
/// field is `null` when it isn't known.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, ts_rs::TS)]
#[serde(rename_all = "camelCase", default)]
pub struct RecordedStop {
    pub crs: Option<String>,
    pub tiploc: Option<String>,
    pub name: Option<String>,
    /// The public times; `workingArrival` and `workingDeparture` are the
    /// railway's own, to the minute.
    pub public_arrival: Option<DateTime<Utc>>,
    pub public_departure: Option<DateTime<Utc>>,
    pub working_arrival: Option<DateTime<Utc>>,
    pub working_departure: Option<DateTime<Utc>>,
    pub actual_arrival: Option<DateTime<Utc>>,
    pub actual_arrival_source: Option<ActualSource>,
    pub actual_departure: Option<DateTime<Utc>>,
    pub actual_departure_source: Option<ActualSource>,
    /// Darwin's last forecast.
    pub forecast_arrival: Option<DateTime<Utc>>,
    pub forecast_departure: Option<DateTime<Utc>>,
    /// Whole minutes against the public time (else the working one); negative
    /// is early.
    pub arrival_delay_minutes: Option<i32>,
    pub departure_delay_minutes: Option<i32>,
    /// The timetable's platform, and the one Darwin last gave.
    pub booked_platform: Option<String>,
    pub platform: Option<String>,
    /// The train ran past without stopping.
    pub skipped: bool,
    pub cancelled: bool,
}

/// A recorded train's cancellation. The stops it took away are the ones marked
/// `cancelled`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ts_rs::TS)]
#[serde(rename_all = "camelCase")]
pub struct RecordedCancellation {
    /// Whether every stop was cancelled, or only some.
    pub full: bool,
    pub reason_code: Option<String>,
    /// `null` when the reason isn't known in words.
    pub reason_text: Option<String>,
    pub at: Option<DateTime<Utc>>,
}

/// `journey_train_records.record`. A reader of a later version must still take
/// this one: a final row is never written again.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct TrainRecord {
    v: i32,
    /// TRUST's status of the train.
    #[serde(default)]
    status: Option<String>,
    #[serde(default)]
    cancellation: Option<RecordedCancellation>,
    #[serde(default)]
    stops: Vec<RecordedStop>,
}

/// What a leg's train did, on each leg of `GET /Journeys/{id}/revisions`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, ts_rs::TS)]
#[serde(rename_all = "camelCase")]
pub struct LegTrainRecord {
    /// `following` until the train is over, which is a day or two after it
    /// ran. It does not mean that the train is still running: `status` says.
    #[ts(as = "crate::ts_values::TrainRecordState")]
    pub state: String,
    /// `rebuilt` when it was put together afterwards.
    #[ts(as = "crate::ts_values::TrainRecordProvenance")]
    pub provenance: String,
    #[ts(as = "Vec<crate::ts_values::TrainRecordSource>")]
    pub sources: Vec<String>,
    /// What wasn't kept; empty while `following`.
    #[ts(as = "Vec<crate::ts_values::TrainRecordGap>")]
    pub missing: Vec<String>,
    pub captured_at: DateTime<Utc>,
    pub completed_at: Option<DateTime<Utc>>,
    /// The day the train started, which can be the day before the leg's
    /// `serviceDate`.
    pub train_date: Option<NaiveDate>,
    /// The train's last status; `null` when it was never reported.
    pub status: Option<String>,
    pub cancellation: Option<RecordedCancellation>,
    pub stops: Vec<RecordedStop>,
    /// The stops of the leg, as indices into `stops`; `null` when they can't be
    /// told.
    pub boarding_index: Option<usize>,
    pub alighting_index: Option<usize>,
    /// How late the train was at the leg's last stop, in minutes; `null` when it
    /// did not arrive there or that isn't known.
    pub arrival_delay_minutes: Option<i32>,
}

/// How far a stop's time may be from the one a leg has booked, on a train that
/// calls there twice.
const MAX_GAP: chrono::Duration = chrono::Duration::minutes(30);

/// The two stops of a leg from `origin` to `destination`, booked at `departure`
/// and `arrival`: the only pair in order, else the one nearest those times.
fn leg_stops(
    stops: &[RecordedStop],
    origin: &str,
    destination: &str,
    departure: Option<DateTime<Utc>>,
    arrival: Option<DateTime<Utc>>,
) -> Option<(usize, usize)> {
    let at = |crs: &str| -> Vec<usize> {
        (0..stops.len())
            .filter(|&i| {
                stops[i]
                    .crs
                    .as_deref()
                    .is_some_and(|c| c.eq_ignore_ascii_case(crs))
            })
            .collect()
    };
    let alights = at(destination);
    let pairs: Vec<(usize, usize)> = at(origin)
        .into_iter()
        .flat_map(|board| {
            alights
                .iter()
                .filter(move |&&alight| board < alight)
                .map(move |&alight| (board, alight))
        })
        .collect();
    if let [only] = pairs.as_slice() {
        return Some(*only);
    }
    let gap = |a: Option<DateTime<Utc>>, b: Option<DateTime<Utc>>| {
        a.zip(b)
            .map(|(a, b)| (a - b).abs())
            .filter(|gap| *gap <= MAX_GAP)
    };
    let mut by_gap: Vec<(chrono::Duration, (usize, usize))> = pairs
        .into_iter()
        .filter_map(|(board, alight)| {
            let (from, to) = (&stops[board], &stops[alight]);
            let left = gap(from.public_departure.or(from.working_departure), departure)?;
            let came = gap(to.public_arrival.or(to.working_arrival), arrival)?;
            Some((left + came, (board, alight)))
        })
        .collect();
    by_gap.sort();
    match by_gap.as_slice() {
        [(first, _), (second, _), ..] if first == second => None,
        [(_, nearest), ..] => Some(*nearest),
        [] => None,
    }
}

// --------------------------------------------------------------------------
// Reading a train's live rows
// --------------------------------------------------------------------------

/// One Darwin location, with the actual times [`DarwinCall`] leaves out.
#[derive(Debug, Clone, sqlx::FromRow)]
struct TimedCall {
    #[sqlx(flatten)]
    call: DarwinCall,
    arrival_at: Option<String>,
    departure_at: Option<String>,
}

/// What Darwin has of a train.
#[derive(Debug, Clone, Default)]
struct DarwinTrain {
    deleted: bool,
    cancel_reason: Option<String>,
    calls: Vec<TimedCall>,
}

/// A train's row in `trains`, by its own date.
#[derive(Debug, Clone, PartialEq, Eq)]
struct HeldTrain {
    trains_id: i64,
    train_uid: String,
    service_date: NaiveDate,
    status: Option<String>,
}

/// What [`read_trains`] makes of a train.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Reading {
    record: TrainRecord,
    sources: Vec<&'static str>,
    /// What isn't known, as it counts once the train is over.
    missing: Vec<&'static str>,
}

impl Reading {
    /// The last time it is booked anywhere.
    fn last_booked(&self) -> Option<DateTime<Utc>> {
        self.record
            .stops
            .iter()
            .flat_map(|stop| [stop.working_arrival, stop.working_departure])
            .flatten()
            .max()
    }
}

/// `darwin_services` and `darwin_calls` of each train: its live service, else a
/// deleted one, and the locations of its newest schedule only, as
/// `ds_store::darwin::calls_for_trains` picks them.
async fn darwin_trains(
    pool: &PgPool,
    trains: &[HeldTrain],
) -> anyhow::Result<HashMap<(String, NaiveDate), DarwinTrain>> {
    #[derive(sqlx::FromRow)]
    struct Service {
        rid: String,
        uid: String,
        ssd: NaiveDate,
        is_deleted: bool,
        cancel_reason: Option<String>,
    }
    #[derive(sqlx::FromRow)]
    struct Call {
        rid: String,
        #[sqlx(flatten)]
        call: TimedCall,
    }
    let uids: Vec<&str> = trains.iter().map(|t| t.train_uid.as_str()).collect();
    let dates: Vec<NaiveDate> = trains.iter().map(|t| t.service_date).collect();
    let services: Vec<Service> = sqlx::query_as(
        "SELECT DISTINCT ON (d.uid, d.ssd) d.rid, d.uid, d.ssd, d.is_deleted, d.cancel_reason \
         FROM (SELECT DISTINCT * FROM UNNEST($1::text[], $2::date[])) AS k(uid, ssd) \
         JOIN darwin_services d ON d.uid = k.uid AND d.ssd = k.ssd \
         ORDER BY d.uid, d.ssd, d.is_deleted, d.message_ts DESC",
    )
    .bind(&uids)
    .bind(&dates)
    .fetch_all(pool)
    .await?;
    let rids: Vec<&str> = services.iter().map(|s| s.rid.as_str()).collect();
    let rows: Vec<Call> = sqlx::query_as(
        "SELECT rid, tiploc, wta, wtd, wtp, planned_platform, is_cancelled, platform, \
                platform_confirmed, platform_suppressed, platform_cis_suppressed, \
                platform_basis, arrival_et, departure_et, updated_at, arrival_at, departure_at \
         FROM (SELECT c.*, MAX(c.schedule_ts) OVER (PARTITION BY c.rid) AS newest \
               FROM darwin_calls c WHERE c.rid = ANY($1)) c \
         WHERE newest IS NULL OR GREATEST(schedule_ts, ts_ts) >= newest",
    )
    .bind(&rids)
    .fetch_all(pool)
    .await?;
    let mut calls: HashMap<String, Vec<TimedCall>> = HashMap::new();
    for row in rows {
        calls.entry(row.rid).or_default().push(row.call);
    }
    Ok(services
        .into_iter()
        .map(|service| {
            let train = DarwinTrain {
                deleted: service.is_deleted,
                cancel_reason: service.cancel_reason,
                calls: calls.remove(&service.rid).unwrap_or_default(),
            };
            ((service.uid, service.ssd), train)
        })
        .collect())
}

/// The stops of the trains the timetable doesn't have (a late-added special),
/// as Darwin has them, else the ones TRUST has reported.
async fn stops_without_timetable(
    pool: &PgPool,
    trains: &[&HeldTrain],
) -> anyhow::Result<HashMap<i64, Vec<JourneyStop>>> {
    if trains.is_empty() {
        return Ok(HashMap::new());
    }
    let requests: Vec<JourneyStopsRequest<'_>> = trains
        .iter()
        .map(|train| JourneyStopsRequest {
            trains_id: train.trains_id,
            train_uid: &train.train_uid,
            service_date: train.service_date,
            calling_points_json: None,
            current_delay_minutes: None,
            skipped_stations: &[],
            platform: None,
            planned_platform: None,
            predicted_late_minutes: None,
        })
        .collect();
    let mut raws: Vec<anyhow::Result<Option<Vec<RawCallingPoint>>>> =
        trains.iter().map(|_| Ok(None)).collect();
    let mut sources = vec![ScheduleSource::Cif; trains.len()];
    let both = LiveStopFallbacks {
        darwin: true,
        trust: true,
    };
    live_stops::fill_fallbacks(pool, &requests, &mut raws, &mut sources, both).await;
    let raws: Vec<Vec<RawCallingPoint>> = raws
        .into_iter()
        .map(|raw| raw.map(Option::unwrap_or_default))
        .collect::<anyhow::Result<_>>()?;
    let mut tiplocs: Vec<String> = raws
        .iter()
        .flatten()
        .map(|p| tiploc_key(&p.tiploc))
        .collect();
    tiplocs.sort();
    tiplocs.dedup();
    if tiplocs.is_empty() {
        return Ok(HashMap::new());
    }
    let crosswalk = queries::crs_for_tiplocs_batch(pool, &tiplocs).await?;
    Ok(trains
        .iter()
        .zip(raws)
        .map(|(train, raw)| {
            let stops = journey::stops_from_calling_points(&raw, &crosswalk, train.service_date);
            (train.trains_id, stops)
        })
        .collect())
}

/// What the live rows say of each of `trains` now, by `trains_id`.
async fn read_trains(pool: &PgPool, trains: &[HeldTrain]) -> anyhow::Result<HashMap<i64, Reading>> {
    if trains.is_empty() {
        return Ok(HashMap::new());
    }
    let ids: Vec<i64> = trains.iter().map(|t| t.trains_id).collect();
    let mut timetabled = journey::calls_for_trains(pool, &ids, |_, _| true).await?;
    timetabled.retain(|_, calls| !calls.stops.is_empty());
    let others: Vec<&HeldTrain> = trains
        .iter()
        .filter(|t| !timetabled.contains_key(&t.trains_id))
        .collect();
    let mut other_stops = stops_without_timetable(pool, &others).await?;
    let mut events = journey::movement_events_for_trains(pool, &ids).await?;
    let mut reasons = reasons::reasons_for_trains(pool, &ids).await?;
    let darwin = darwin_trains(pool, trains).await?;

    let mut stops: HashMap<i64, (bool, Vec<JourneyStop>)> = HashMap::new();
    for train in trains {
        let id = train.trains_id;
        let own = match timetabled.remove(&id) {
            Some(calls) => (true, calls.stops),
            None => (false, other_stops.remove(&id).unwrap_or_default()),
        };
        stops.insert(id, own);
    }
    let crs: Vec<String> = stops
        .values()
        .flat_map(|(_, stops)| stops)
        .filter_map(|stop| stop.crs.clone())
        .collect::<HashSet<_>>()
        .into_iter()
        .collect();
    let names = queries::station_names_for_crs_batch(pool, &crs).await?;

    let nothing = DarwinTrain::default();
    Ok(trains
        .iter()
        .map(|train| {
            let id = train.trains_id;
            let (in_timetable, mut stops) = stops.remove(&id).unwrap_or_default();
            journey::apply_station_names(&mut stops, &names);
            let reading = read_train(
                train.status.as_deref(),
                in_timetable,
                stops,
                &events.remove(&id).unwrap_or_default(),
                &reasons.remove(&id).unwrap_or_default(),
                darwin
                    .get(&(train.train_uid.clone(), train.service_date))
                    .unwrap_or(&nothing),
            );
            (id, reading)
        })
        .collect())
}

/// What Darwin adds to a stop.
#[derive(Debug, Clone, Default)]
struct DarwinStop {
    arrived: Option<DateTime<Utc>>,
    departed: Option<DateTime<Utc>>,
    forecast_arrival: Option<DateTime<Utc>>,
    forecast_departure: Option<DateTime<Utc>>,
    platform: Option<String>,
    cancelled: bool,
}

/// What Darwin has of each of `stops`, by index.
fn darwin_stops(stops: &[JourneyStop], darwin: &DarwinTrain) -> Vec<DarwinStop> {
    let calls: Vec<DarwinCall> = darwin.calls.iter().map(|c| c.call.clone()).collect();
    (0..stops.len())
        .map(|index| {
            let Some(found) = find_call(stops, index, &calls) else {
                return DarwinStop::default();
            };
            let TimedCall {
                call,
                arrival_at,
                departure_at,
            } = &darwin.calls[found];
            let arrival = stops[index].timetable.scheduled_arrival();
            let departure = stops[index].timetable.scheduled_departure();
            DarwinStop {
                arrived: instant_near(arrival_at.as_deref(), arrival),
                departed: instant_near(departure_at.as_deref(), departure),
                forecast_arrival: instant_near(call.arrival_et.as_deref(), arrival),
                forecast_departure: instant_near(call.departure_et.as_deref(), departure),
                platform: call.platform.clone().filter(|_| !call.platform_hidden()),
                cancelled: call.is_cancelled,
            }
        })
        .collect()
}

/// One actual time of a stop.
#[derive(Debug, Clone, Copy, Default)]
struct Actual {
    at: Option<DateTime<Utc>>,
    source: Option<ActualSource>,
    delay_minutes: Option<i32>,
}

/// The time TRUST reported at `stop`, with the delay by its own times
/// (`report`, the last `ARRIVAL` or `DEPARTURE` there), else Darwin's against
/// the timetable.
fn actual(
    stop: &JourneyStop,
    trust: Option<DateTime<Utc>>,
    report: Option<&MovementEventRow>,
    darwin: Option<DateTime<Utc>>,
    scheduled: Option<DateTime<Utc>>,
) -> Actual {
    if trust.is_some() {
        return Actual {
            at: trust,
            source: Some(ActualSource::Trust),
            delay_minutes: report
                .and_then(|event| journey::reported_stop_delay(stop, event))
                .map(|delay| delay.minutes),
        };
    }
    Actual {
        at: darwin,
        source: darwin.map(|_| ActualSource::Darwin),
        delay_minutes: darwin
            .zip(scheduled)
            .and_then(|(at, due)| common::trust_timestamp::plausible_delay_minutes(at, due)),
    }
}

/// `stop`, with TRUST's reports of it on it, as recorded. `reports` are those
/// reports. Its cancellation is not known yet.
fn recorded_stop(
    stop: &JourneyStop,
    reports: &[&MovementEventRow],
    darwin: &DarwinStop,
) -> RecordedStop {
    let skipped = stop.stop_status == StopStatus::Skipped;
    let last = |kind: &str| {
        reports
            .iter()
            .rfind(|e| e.event_type.as_deref() == Some(kind) && e.actual_timestamp.is_some())
            .copied()
    };
    // A time Darwin left on a call the train did not make is no evidence.
    let made = |at: Option<DateTime<Utc>>| at.filter(|_| !skipped && !darwin.cancelled);
    let timetable = &stop.timetable;
    let arrival = actual(
        stop,
        stop.actual_arrival,
        last("ARRIVAL"),
        made(darwin.arrived),
        timetable.scheduled_arrival(),
    );
    let departure = actual(
        stop,
        stop.actual_departure,
        last("DEPARTURE"),
        made(darwin.departed),
        timetable.scheduled_departure(),
    );
    RecordedStop {
        crs: stop.crs.clone(),
        tiploc: stop.tiploc.clone(),
        name: stop.name.clone(),
        public_arrival: timetable.public_arrival,
        public_departure: timetable.public_departure,
        working_arrival: timetable.working_minute_arrival,
        working_departure: timetable.working_minute_departure,
        actual_arrival: arrival.at,
        actual_arrival_source: arrival.source,
        actual_departure: departure.at,
        actual_departure_source: departure.source,
        forecast_arrival: darwin.forecast_arrival,
        forecast_departure: darwin.forecast_departure,
        arrival_delay_minutes: arrival.delay_minutes,
        departure_delay_minutes: departure.delay_minutes,
        booked_platform: stop.booked_platform.clone(),
        platform: darwin.platform.clone(),
        skipped,
        cancelled: false,
    }
}

/// One train from its rows: the movements and reasons as the journey page reads
/// them, then Darwin. `stops` have nothing on them yet.
fn read_train(
    status: Option<&str>,
    in_timetable: bool,
    mut stops: Vec<JourneyStop>,
    events: &[MovementEventRow],
    reasons: &StoredReasons,
    darwin: &DarwinTrain,
) -> Reading {
    journey::overlay_movement_events(&mut stops, events);
    // No list of skipped stations: that one can come from a station board.
    journey::apply_stop_status(&mut stops, &[]);
    let visits = journey::assign_visits_to_stops(&stops, events);
    let from_darwin = darwin_stops(&stops, darwin);
    let mut recorded: Vec<RecordedStop> = Vec::with_capacity(stops.len());
    for (index, stop) in stops.iter_mut().enumerate() {
        let reports: Vec<&MovementEventRow> = visits[index]
            .iter()
            .flat_map(|visit| &visit.members)
            .map(|&member| &events[member])
            .collect();
        let record = recorded_stop(stop, &reports, &from_darwin[index]);
        // Darwin's times too, so that a call only it reported counts as made.
        stop.actual_arrival = record.actual_arrival;
        stop.actual_departure = record.actual_departure;
        recorded.push(record);
    }

    let derived = cancellation::derive(status, Some(reasons), Some(&mut stops));
    let is_public = |stop: &JourneyStop| {
        stop.timetable.public_arrival.is_some() || stop.timetable.public_departure.is_some()
    };
    let has_public = stops.iter().any(is_public);
    let kept: Vec<RecordedStop> = recorded
        .into_iter()
        .zip(&stops)
        .zip(&from_darwin)
        // A stop a passenger can use, as the cancellation counts them.
        .filter(|((_, stop), _)| {
            !stop.timetable.passing_point && (!has_public || is_public(stop))
        })
        .map(|((mut record, stop), theirs)| {
            let made = record.actual_arrival.is_some() || record.actual_departure.is_some();
            record.cancelled = stop.cancelled || (!made && (theirs.cancelled || darwin.deleted));
            record
        })
        .collect();

    let cancelled = kept.iter().filter(|stop| stop.cancelled).count();
    let whole_train = kept.is_empty() && (status == Some("cancelled") || darwin.deleted);
    let cancellation = (cancelled > 0 || whole_train).then(|| {
        let trust = derived.as_ref().and_then(|c| c.reason.clone());
        RecordedCancellation {
            full: cancelled == kept.len(),
            reason_code: trust
                .as_ref()
                .and_then(|reason| reason.code.clone())
                .or_else(|| darwin.cancel_reason.clone()),
            reason_text: trust.and_then(|reason| reason.text),
            at: derived.as_ref().and_then(|c| c.at),
        }
    });

    let heard = status.is_some_and(|status| status != "awaiting_activation");
    let sources = named(&[
        ("timetable", in_timetable),
        (
            "trust",
            heard || !events.is_empty() || *reasons != StoredReasons::default(),
        ),
        ("darwin", darwin.deleted || !darwin.calls.is_empty()),
    ]);
    Reading {
        missing: gaps(in_timetable, cancellation.as_ref(), &kept),
        sources,
        record: TrainRecord {
            v: VERSION,
            status: status.map(str::to_string),
            cancellation,
            stops: kept,
        },
    }
}

/// The names that are true.
fn named(all: &[(&'static str, bool)]) -> Vec<&'static str> {
    all.iter()
        .filter(|(_, is)| *is)
        .map(|(name, _)| *name)
        .collect()
}

/// What isn't known of a train that is over. One that never ran has no times or
/// platforms to miss.
fn gaps(
    in_timetable: bool,
    cancellation: Option<&RecordedCancellation>,
    stops: &[RecordedStop],
) -> Vec<&'static str> {
    let ran = cancellation.is_none_or(|c| !c.full);
    let lacks = |has: fn(&RecordedStop) -> bool| ran && !stops.iter().any(has);
    named(&[
        ("timetable", !in_timetable),
        (
            "actual_times",
            lacks(|s| s.actual_arrival.is_some() || s.actual_departure.is_some()),
        ),
        (
            "forecasts",
            lacks(|s| s.forecast_arrival.is_some() || s.forecast_departure.is_some()),
        ),
        ("platforms", lacks(|s| s.platform.is_some())),
        (
            "reasons",
            cancellation.is_some_and(|c| c.reason_text.is_none()),
        ),
    ])
}

// --------------------------------------------------------------------------
// Writing
// --------------------------------------------------------------------------

/// A train of a version of a changed journey, with no record or one that is
/// `following`.
#[derive(Debug, Clone, sqlx::FromRow)]
struct Open {
    journey_id: i64,
    trains_id: i64,
    train_uid: String,
    /// When the change that made it part of a changed journey was made.
    kept_at: DateTime<Utc>,
    /// The `trains` row's; `None` when it has gone.
    service_date: Option<NaiveDate>,
    status: Option<String>,
    /// The record there is, if any.
    stored: Option<serde_json::Value>,
}

impl Open {
    fn held(&self) -> Option<HeldTrain> {
        Some(HeldTrain {
            trains_id: self.trains_id,
            train_uid: self.train_uid.clone(),
            service_date: self.service_date?,
            status: self.status.clone(),
        })
    }
}

/// The [`Open`] trains of journey `$1`, or of every journey: those dated up to
/// `$2` if given, after `($3, $4)`, at most `$5`. One whose `trains` row now
/// names another train counts as gone.
const OPEN_SQL: &str = "\
WITH changed AS ( \
    SELECT journey_id, MIN(created_at) FILTER (WHERE revision_no > 1) AS changed_at \
    FROM journey_revisions WHERE $1::BIGINT IS NULL OR journey_id = $1 \
    GROUP BY journey_id HAVING MAX(revision_no) > 1), \
named AS ( \
    SELECT r.journey_id, l.trains_id, MIN(l.train_uid) AS train_uid, \
           GREATEST(MIN(r.created_at), MIN(c.changed_at)) AS kept_at \
    FROM changed c \
    JOIN journey_revisions r ON r.journey_id = c.journey_id \
    JOIN journey_revision_legs l ON l.revision_id = r.id \
    WHERE l.trains_id IS NOT NULL AND l.train_uid IS NOT NULL \
    GROUP BY r.journey_id, l.trains_id) \
SELECT n.journey_id, n.trains_id, COALESCE(t.train_uid, n.train_uid) AS train_uid, n.kept_at, \
       t.service_date, cs.status, rec.record AS stored \
FROM named n \
LEFT JOIN journey_train_records rec \
       ON rec.journey_id = n.journey_id AND rec.trains_id = n.trains_id \
LEFT JOIN trains t ON t.id = n.trains_id AND UPPER(t.train_uid) = UPPER(n.train_uid) \
LEFT JOIN train_current_state cs ON cs.trains_id = t.id \
WHERE (rec.trains_id IS NULL OR rec.state = 'following') \
  AND ($2::DATE IS NULL OR t.id IS NULL OR t.service_date <= $2) \
  AND (n.journey_id, n.trains_id) > ($3, $4) \
ORDER BY n.journey_id, n.trains_id LIMIT $5";

async fn open_trains(
    executor: impl sqlx::PgExecutor<'_>,
    journey_id: Option<i64>,
    up_to: Option<NaiveDate>,
    after: (i64, i64),
) -> anyhow::Result<Vec<Open>> {
    Ok(sqlx::query_as(OPEN_SQL)
        .bind(journey_id)
        .bind(up_to)
        .bind(after.0)
        .bind(after.1)
        .bind(BATCH)
        .fetch_all(executor)
        .await?)
}

/// `recorded` for a change made since `since`, or a train that hadn't started
/// by then; else `rebuilt`. Set when the row is first written and never changed.
fn provenance(open: &Open, since: DateTime<Utc>) -> &'static str {
    let ran_since = open
        .service_date
        .is_some_and(|date| date > common::zone::london_date(since));
    if open.kept_at >= since || ran_since {
        "recorded"
    } else {
        "rebuilt"
    }
}

/// Starts following the trains of journey `journey_id` when a change has just
/// kept a version of it: the station boards of an earlier version's train are
/// polled only while it has a `following` record. [`run`] fills it in. In a
/// savepoint, so that a change is never lost to it.
pub(crate) async fn follow(conn: &mut sqlx::PgConnection, journey_id: i64) -> anyhow::Result<()> {
    let Some(since) = since() else {
        return Ok(());
    };
    let mut tx = sqlx::Connection::begin(&mut *conn).await?;
    let written = start_following(&mut tx, journey_id, since).await;
    match written {
        Ok(()) => tx.commit().await?,
        Err(err) => {
            tx.rollback().await?;
            tracing::warn!(error = ?err, journey_id, "could not start following a journey's trains");
        }
    }
    Ok(())
}

async fn start_following(
    conn: &mut sqlx::PgConnection,
    journey_id: i64,
    since: DateTime<Utc>,
) -> anyhow::Result<()> {
    let empty = serde_json::json!({ "v": VERSION, "stops": [] });
    for open in open_trains(&mut *conn, Some(journey_id), None, (0, 0)).await? {
        let Some(date) = open.service_date else {
            continue;
        };
        sqlx::query(
            "INSERT INTO journey_train_records \
                 (journey_id, trains_id, train_uid, service_date, state, provenance, record) \
             VALUES ($1, $2, $3, $4, 'following', $5, $6) \
             ON CONFLICT (journey_id, trains_id) DO NOTHING",
        )
        .bind(journey_id)
        .bind(open.trains_id)
        .bind(&open.train_uid)
        .bind(date)
        .bind(provenance(&open, since))
        .bind(&empty)
        .execute(&mut *conn)
        .await?;
    }
    Ok(())
}

/// A row as [`write`] puts it.
#[derive(Debug, Clone, PartialEq)]
struct Row {
    state: &'static str,
    /// `None` leaves the record there is, with its `sources`.
    reading: Option<Reading>,
}

/// Whether a train is over, so that its record can be closed: its day is past,
/// it finished or was cancelled, and late reports are in; or two days on,
/// whatever is known by then (`leg_outcomes::decide`).
fn is_over(train: &HeldTrain, last_booked: Option<DateTime<Utc>>, now: DateTime<Utc>) -> bool {
    let today = common::zone::london_date(now);
    let settled = matches!(train.status.as_deref(), Some("completed" | "cancelled"))
        && last_booked.is_none_or(|last| now >= last + LATE_REPORTS);
    train.service_date < today - chrono::Days::new(1) || (train.service_date < today && settled)
}

/// What to write for `open`, given what its live rows say.
fn decide(open: &Open, reading: Option<Reading>, now: DateTime<Utc>) -> Row {
    if let Some((train, reading)) = open.held().zip(reading) {
        let over = is_over(&train, reading.last_booked(), now);
        return Row {
            state: if over { "final" } else { "following" },
            reading: Some(reading),
        };
    }
    // The train's row has gone: what was written before stands. Just started,
    // it holds nothing.
    let has_stops = open
        .stored
        .as_ref()
        .and_then(|record| record.get("stops")?.as_array())
        .is_some_and(|stops| !stops.is_empty());
    Row {
        state: if has_stops { "final" } else { "not_kept" },
        reading: None,
    }
}

/// Writes one row, unless it is `final` or `not_kept` by now or the journey has
/// gone. Whether it was written.
async fn write(
    pool: &PgPool,
    open: &Open,
    row: &Row,
    since: DateTime<Utc>,
    now: DateTime<Utc>,
) -> anyhow::Result<bool> {
    let completed_at = (row.state == "final").then_some(now);
    let written = match (&row.reading, row.state) {
        (Some(reading), _) => {
            let missing: &[&str] = if completed_at.is_some() {
                &reading.missing
            } else {
                &[]
            };
            sqlx::query(
                "INSERT INTO journey_train_records \
                     (journey_id, trains_id, train_uid, service_date, state, provenance, \
                      sources, missing, record, captured_at, completed_at) \
                 SELECT j.id, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11 \
                 FROM journeys j WHERE j.id = $1 \
                 ON CONFLICT (journey_id, trains_id) DO UPDATE SET \
                     state = EXCLUDED.state, sources = EXCLUDED.sources, \
                     missing = EXCLUDED.missing, record = EXCLUDED.record, \
                     captured_at = EXCLUDED.captured_at, completed_at = EXCLUDED.completed_at \
                 WHERE journey_train_records.state = 'following'",
            )
            .bind(open.journey_id)
            .bind(open.trains_id)
            .bind(&open.train_uid)
            .bind(open.service_date)
            .bind(row.state)
            .bind(provenance(open, since))
            .bind(&reading.sources)
            .bind(missing)
            .bind(sqlx::types::Json(&reading.record))
            .bind(now)
            .bind(completed_at)
            .execute(pool)
            .await?
        }
        (None, "final") => {
            sqlx::query(
                "UPDATE journey_train_records SET state = 'final', completed_at = $3 \
                 WHERE journey_id = $1 AND trains_id = $2 AND state = 'following'",
            )
            .bind(open.journey_id)
            .bind(open.trains_id)
            .bind(now)
            .execute(pool)
            .await?
        }
        (None, _) => {
            sqlx::query(
                "INSERT INTO journey_train_records \
                     (journey_id, trains_id, train_uid, state, provenance, captured_at) \
                 SELECT j.id, $2, $3, 'not_kept', 'rebuilt', $4 FROM journeys j WHERE j.id = $1 \
                 ON CONFLICT (journey_id, trains_id) DO UPDATE SET \
                     state = 'not_kept', record = NULL, sources = '{}', missing = '{}', \
                     captured_at = EXCLUDED.captured_at \
                 WHERE journey_train_records.state = 'following'",
            )
            .bind(open.journey_id)
            .bind(open.trains_id)
            .bind(&open.train_uid)
            .bind(now)
            .execute(pool)
            .await?
        }
    };
    Ok(written.rows_affected() > 0)
}

/// Writes or refreshes the record of every train that has run, or runs today,
/// in any version of a changed journey, and closes those that are over. This is
/// also what fills in the journeys from before it was switched on, as far as
/// their trains' rows are still held. Returns how many rows it wrote.
pub(crate) async fn write_records(
    pool: &PgPool,
    since: DateTime<Utc>,
    now: DateTime<Utc>,
) -> anyhow::Result<u64> {
    let today = common::zone::london_date(now);
    let mut after = (0, 0);
    let mut written = 0;
    for _ in 0..MAX_BATCHES {
        let batch = open_trains(pool, None, Some(today), after).await?;
        let Some(last) = batch.last() else { break };
        after = (last.journey_id, last.trains_id);
        let mut held: Vec<HeldTrain> = batch.iter().filter_map(Open::held).collect();
        held.sort_by_key(|train| train.trains_id);
        held.dedup_by_key(|train| train.trains_id);
        let readings = read_trains(pool, &held).await?;
        for open in &batch {
            let reading = readings.get(&open.trains_id).cloned();
            let row = decide(open, reading, now);
            match write(pool, open, &row, since, now).await {
                Ok(true) => written += 1,
                Ok(false) => {}
                // One journey deleted meanwhile, say; the others go on.
                Err(err) => tracing::warn!(
                    error = ?err,
                    journey_id = open.journey_id,
                    "could not write what a journey's train did"
                ),
            }
        }
        if i64::try_from(batch.len()).unwrap_or(i64::MAX) < BATCH {
            break;
        }
    }
    Ok(written)
}

/// The hourly pass, beside `leg_outcomes`'. Best effort: a failure is logged,
/// holds nothing else up and is tried again the next hour.
///
/// Trains matched to a time window go on the earlier versions that had it even
/// while records are off: a train no version names is held for nobody.
pub async fn run(pool: &PgPool, now: DateTime<Utc>) {
    if let Err(err) = crate::data::journey_revisions::fill_matched_versions(pool).await {
        tracing::warn!(error = ?err, "could not add matched trains to earlier versions");
    }
    let Some(since) = since() else { return };
    match write_records(pool, since, now).await {
        Ok(written) if written > 0 => tracing::info!(written, "wrote what journeys' trains did"),
        Ok(_) => {}
        Err(err) => tracing::warn!(error = ?err, "could not write what journeys' trains did"),
    }
    match overdue(pool, now).await {
        Ok(overdue) => {
            #[expect(clippy::cast_precision_loss, reason = "a small count")]
            metrics::gauge!(ds_runtime::metrics::metric_name(OVERDUE_METRIC)).set(overdue as f64);
            if overdue > 0 {
                tracing::warn!(
                    overdue,
                    "journey train records still open days after the train"
                );
            }
        }
        Err(err) => tracing::warn!(error = ?err, "could not count the open journey train records"),
    }
}

async fn overdue(pool: &PgPool, now: DateTime<Utc>) -> anyhow::Result<i64> {
    let before = common::zone::london_date(now) - chrono::Days::new(OVERDUE_DAYS);
    Ok(sqlx::query_scalar(
        "SELECT COUNT(*) FROM journey_train_records \
         WHERE state = 'following' AND service_date < $1",
    )
    .bind(before)
    .fetch_one(pool)
    .await?)
}

// --------------------------------------------------------------------------
// Serving
// --------------------------------------------------------------------------

#[derive(Debug, Clone, sqlx::FromRow)]
struct StoredRecord {
    trains_id: i64,
    service_date: Option<NaiveDate>,
    state: String,
    provenance: String,
    sources: Vec<String>,
    missing: Vec<String>,
    record: Option<serde_json::Value>,
    captured_at: DateTime<Utc>,
    completed_at: Option<DateTime<Utc>>,
}

/// Puts on each leg of `revisions`, journey `journey_id`'s, what its train did.
/// While records are written, a train that is not over is read from its live
/// rows, so the answer is not up to an hour old. A leg with no train, and every
/// leg of a journey never changed, has none.
pub(crate) async fn attach(
    pool: &PgPool,
    journey_id: i64,
    revisions: &mut [Revision],
    now: DateTime<Utc>,
) -> anyhow::Result<()> {
    if revisions.len() < 2 {
        return Ok(());
    }
    let stored: Vec<StoredRecord> = sqlx::query_as(
        "SELECT trains_id, service_date, state, provenance, sources, missing, record, \
                captured_at, completed_at \
         FROM journey_train_records WHERE journey_id = $1",
    )
    .bind(journey_id)
    .fetch_all(pool)
    .await?;
    let mut records: HashMap<i64, StoredRecord> =
        stored.into_iter().map(|row| (row.trains_id, row)).collect();
    if let Some(since) = since()
        && let Err(err) = read_live(pool, journey_id, since, now, &mut records).await
    {
        tracing::warn!(error = ?err, journey_id, "serving the train records as stored");
    }
    for leg in revisions.iter_mut().flat_map(|r| &mut r.legs) {
        let Some(row) = leg.trains_id.and_then(|id| records.get(&id)) else {
            continue;
        };
        let record: Option<TrainRecord> = match row.record.clone().map(serde_json::from_value) {
            None => None,
            Some(Ok(record)) => Some(record),
            Some(Err(err)) => {
                tracing::warn!(error = ?err, journey_id, "unreadable journey train record");
                continue;
            }
        };
        let (status, cancellation, stops) = record.map_or_else(Default::default, |record| {
            (record.status, record.cancellation, record.stops)
        });
        let ends = leg
            .origin_crs
            .as_deref()
            .zip(leg.destination_crs.as_deref())
            .and_then(|(origin, destination)| {
                leg_stops(
                    &stops,
                    origin,
                    destination,
                    leg.booked_departure,
                    leg.booked_arrival,
                )
            });
        leg.record = Some(LegTrainRecord {
            state: row.state.clone(),
            provenance: row.provenance.clone(),
            sources: row.sources.clone(),
            missing: row.missing.clone(),
            captured_at: row.captured_at,
            completed_at: row.completed_at,
            train_date: row.service_date,
            status,
            cancellation,
            boarding_index: ends.map(|(board, _)| board),
            alighting_index: ends.map(|(_, alight)| alight),
            arrival_delay_minutes: ends.and_then(|(_, alight)| stops[alight].arrival_delay_minutes),
            stops,
        });
    }
    Ok(())
}

/// Replaces the `following` records of a journey, and adds the ones not written
/// yet, from its trains' live rows. Nothing is stored.
async fn read_live(
    pool: &PgPool,
    journey_id: i64,
    since: DateTime<Utc>,
    now: DateTime<Utc>,
    records: &mut HashMap<i64, StoredRecord>,
) -> anyhow::Result<()> {
    let open = open_trains(pool, Some(journey_id), None, (0, 0)).await?;
    let held: Vec<HeldTrain> = open.iter().filter_map(Open::held).collect();
    let mut readings = read_trains(pool, &held).await?;
    for open in open {
        let Some(reading) = readings.remove(&open.trains_id) else {
            continue;
        };
        let provenance = records.get(&open.trains_id).map_or_else(
            || provenance(&open, since).to_string(),
            |r| r.provenance.clone(),
        );
        records.insert(
            open.trains_id,
            StoredRecord {
                trains_id: open.trains_id,
                service_date: open.service_date,
                state: "following".to_string(),
                provenance,
                sources: reading.sources.iter().map(ToString::to_string).collect(),
                missing: Vec::new(),
                record: Some(serde_json::to_value(&reading.record)?),
                captured_at: now,
                completed_at: None,
            },
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests;

#[cfg(test)]
mod db_tests;
