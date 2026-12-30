//! Merges a train's scheduled timetable (from `trains.calling_points` when
//! schedule-matching has populated it, else reconstructed from
//! `schedule_calling_points_full`, see `queries::list_calling_point_departures_for_train`'s
//! own doc comment for why this replaced `schedule_destination_departures`
//! here 2026-09-23) with the latest reported movement event per location,
//! into one ordered `JourneyStop[]` -- the primary data source for the
//! train detail page's timeline. See
//! docs/superpowers/specs/2026-09-08-journey-timetable-overlay-design.md.

use std::collections::{BTreeMap, HashMap};

use chrono::{DateTime, Duration, NaiveDate, Utc};
use sqlx::PgPool;

#[cfg(test)]
use crate::data::eta_blend::london_to_utc;
use crate::data::live_stops::{LiveStopFallbacks, ScheduleSource};
use crate::data::queries;
use crate::data::tiploc_locations::LocationInfo;

// Moved to ds_store::trains::types (ingest architecture plan 1A.4)
pub use ds_store::trains::types::{
    JourneyStop, PlatformBasis, PlatformStatus, SkipSource, StopStatus, StopTimetable,
};
use ds_store::trains::types::{RawCallingPoint, RawTimetable, tiploc_key};

/// This process's own "log this TIPLOC at least once" dedup set for
/// [`log_if_unresolved_booked_stop`] -- see `ds_runtime::log_once::LogOnceSet`'s
/// own doc comment for why a plain, in-memory, process-lifetime set (not a
/// DB table) is the right posture here.
static UNRESOLVED_STATION_TIPLOC_LOG: std::sync::LazyLock<ds_runtime::log_once::LogOnceSet> =
    std::sync::LazyLock::new(ds_runtime::log_once::LogOnceSet::new);

/// The query-time half of this codebase's "a calling point that looks like
/// it should be a real station never silently vanishes from production
/// logs" observability story -- added for the 2026-09-23 production
/// incident (train `Y80908`) this whole module's Northampton/`NMPTN` fix
/// addressed. The parse-time half,
/// `schedule_query::unresolved_booked_tiplocs`, catches the same class of
/// gap once per whole-network CIF publish in `schedule-reference`; this one
/// catches it again wherever a single train's journey is actually rendered
/// (belt and braces across two different processes/views of the same
/// underlying data, not redundant).
///
/// Fires exactly when `cp` carries a genuine booked time of its own (an
/// `Origin`'s `booked_departure`, a `Terminate`'s `booked_arrival`, or
/// either side of an `Intermediate`'s pair -- "a real, timed stop, not a
/// bare pass-through", the same signal
/// `schedule_query::unresolved_booked_tiplocs` uses) AND `resolved_crs` is
/// `None`. `None` here means this TIPLOC has NO crosswalk row at all -- in
/// NEITHER `tiploc_crs` NOR `stanox_crs`, since `resolved_crs` comes from
/// [`queries::crs_for_tiplocs_batch`], which reads the UNION of both as of
/// Task 3 of
/// docs/superpowers/plans/2026-09-24-tiploc-crs-crosswalk-plan.md -- not
/// merely a non-bookable one. A resolved-but-X-prefixed pseudo-CRS
/// (Some, then filtered out by [`queries::is_bookable_crs`] at
/// [`stops_from_calling_points`]'s own call site) is the OTHER,
/// legitimate-non-station case and is deliberately silent here; see
/// `queries::is_bookable_crs`'s own doc comment for the real examples
/// (`HANSLPJ`/`XHN` etc.) this codebase already knows are not stations. A
/// completely unresolved TIPLOC is this codebase's strongest
/// available "this might genuinely be a real, unmapped station" signal --
/// this app's own CIF pipeline doesn't decode the Activity/public-time
/// fields that would let it do any better (see
/// `schedule_query::records`'s own module doc "Non-goals" list).
///
/// Logged at `warn`, deduplicated by TIPLOC for this process's whole
/// lifetime via `UNRESOLVED_STATION_TIPLOC_LOG` -- a real, actionable
/// data-quality signal, but not urgent enough to page anyone, and this
/// query path runs on every journey-view request for as long as the gap
/// remains unfixed, so anything less than real deduplication would flood
/// the logs for an already-known gap.
/// The pure "looks like a station" heuristic itself, split out of
/// [`log_if_unresolved_booked_stop`] purely so it is exercisable by a plain
/// `cargo test -p api --lib` unit test with no static/dedup state involved
/// -- same "split pure logic from the I/O/dedup wrapper" convention this
/// module already applies elsewhere (see [`stops_from_calling_points`]'s
/// own doc comment).
///
/// `true` exactly when `cp` carries a genuine booked time of its own AND
/// `resolved_crs` is `None` (not merely non-bookable) -- see
/// [`log_if_unresolved_booked_stop`]'s own doc comment for the full
/// reasoning.
fn is_unresolved_booked_stop(cp: &RawCallingPoint, resolved_crs: Option<&String>) -> bool {
    resolved_crs.is_none() && (cp.booked_arrival.is_some() || cp.booked_departure.is_some())
}

fn log_if_unresolved_booked_stop(
    cp: &RawCallingPoint,
    tiploc: &str,
    resolved_crs: Option<&String>,
    service_date: NaiveDate,
) {
    if !is_unresolved_booked_stop(cp, resolved_crs) {
        return;
    }
    if !UNRESOLVED_STATION_TIPLOC_LOG.should_log(tiploc) {
        return;
    }
    tracing::warn!(
        tiploc = %tiploc,
        raw_tiploc = %cp.tiploc,
        kind = ?cp.kind,
        service_date = %service_date,
        "journey calling point has a booked time but no tiploc_crs or stanox_crs row at all \
         (not even an X-prefixed Network Rail pseudo-CRS) -- looks like it could be a real, \
         unmapped station rather than a legitimate non-station junction/timing point; logged \
         once per process"
    );
}

/// Resolves a deserialized `trains.calling_points` blob into the base
/// `JourneyStop` list, given an already-fetched TIPLOC->CRS map.
///
/// Split out of [`build_journey_stops`] purely so the TIPLOC-key contract
/// (see [`tiploc_key`]) is exercisable by a plain `cargo test -p api --lib`
/// unit test rather than only by the `#[ignore]`d, live-database tests at
/// the bottom of this module -- the padding bug this guards against shipped
/// precisely because no DB-free test could see it.
pub(crate) fn stops_from_calling_points(
    raw: &[RawCallingPoint],
    tiploc_to_crs: &HashMap<String, String>,
    service_date: NaiveDate,
) -> Vec<JourneyStop> {
    let mut stops: Vec<JourneyStop> = raw
        .iter()
        .map(|cp| {
            let key = tiploc_key(&cp.tiploc);
            let resolved = tiploc_to_crs.get(&key);
            log_if_unresolved_booked_stop(cp, &key, resolved, service_date);
            let crs = resolved
                // See `queries::is_bookable_crs`'s own doc comment: an
                // X-prefixed pseudo-CRS is not a real, displayable station
                // identity, so a stop that only resolves to one of those is
                // treated exactly like one that didn't resolve at all.
                // Shared with `schedule_matching::find_schedule_match`,
                // `routes::lines::get_line_trains`, and
                // `render::schedule_departure_json` -- see that function's
                // own doc comment for why it lives in `queries` now, not
                // here.
                .filter(|crs| queries::is_bookable_crs(crs))
                .cloned();
            JourneyStop::from_calling_point(cp, crs, service_date)
        })
        .collect();
    date_passes_in_order(&mut stops);
    stops
}

/// A passing point has no booked time of its own, so a schedule stored
/// before `schedule_query::resolve` dated passes by their own time carries
/// the PREVIOUS call's day offset on a pass just after midnight, which then
/// read a day early in the detailed working-timetable view. The train never
/// goes back in time: a pass more than 12 hours before the latest working
/// time ahead of it is the next day.
fn date_passes_in_order(stops: &mut [JourneyStop]) {
    let mut latest: Option<DateTime<Utc>> = None;
    for stop in stops {
        let t = &mut stop.timetable;
        if let (Some(pass), Some(previous)) = (t.working_pass, latest)
            && previous - pass > Duration::hours(12)
        {
            t.working_pass = Some(pass + Duration::days(1));
        }
        latest = [
            t.working_arrival,
            t.working_departure,
            t.working_pass,
            latest,
        ]
        .into_iter()
        .flatten()
        .max();
    }
}

/// Fills in each stop's `name` from an already-fetched CRS->name map
/// (`queries::station_names_for_crs_batch`) -- the second half of the
/// TIPLOC->CRS->name chain, split out of [`build_journey_stops`] for
/// exactly the same reason [`stops_from_calling_points`] is: chained
/// straight onto that function's own output, this is the DB-free unit
/// test's route to proving the WHOLE chain (a stop whose feed data
/// supplies only a TIPLOC ends up with a real display `name`), not just
/// the TIPLOC->CRS half `stops_from_calling_points` alone can exercise.
///
/// A CRS the map has no entry for (no `stations` row, or `stop.crs` itself
/// is `None` because the TIPLOC never resolved) leaves `name` as whatever
/// it already was -- `None` on a freshly-built stop -- never a fabricated
/// placeholder; the by-index/pin-endpoint fallback for that case is a
/// client-side, rendering-time decision (`frontend/components/
/// JourneyTimeline.tsx`'s `journeyStopLabel`), not something this
/// server-side pass second-guesses.
pub(crate) fn apply_station_names(stops: &mut [JourneyStop], names: &HashMap<String, String>) {
    for stop in stops {
        if let Some(crs) = &stop.crs {
            stop.name = names.get(&crs.to_uppercase()).cloned();
        }
    }
}

/// Fills in each stop's `location_type` and `parent_crs`, and the `name` of
/// any stop the station-name pass left unnamed, from `tiploc_locations`
/// (with its CORPUS fallback), keyed by the stop's normalised TIPLOC.
///
/// A stop with a CRS is a `station` whatever the location row says, and
/// keeps its station name; one whose CRS has no `stations` row takes the
/// location's name instead of none. Every other stop takes the location's
/// display name, type and parent. Pure, like [`apply_station_names`].
fn apply_locations(stops: &mut [JourneyStop], locations: &HashMap<String, LocationInfo>) {
    for stop in stops {
        let info = stop
            .tiploc
            .as_ref()
            .and_then(|tiploc| locations.get(tiploc));
        if stop.crs.is_some() {
            stop.location_type = Some(common::location_naming::LocationType::Station);
            if stop.name.is_none() {
                stop.name = info.map(|info| info.name.clone());
            }
            continue;
        }
        let Some(info) = info else {
            continue;
        };
        stop.name = Some(info.display_name.clone());
        stop.location_type = Some(info.location_type);
        stop.parent_crs.clone_from(&info.parent_crs);
    }
}

/// Converts one `schedule_calling_points_full` row into the same
/// `RawCallingPoint` shape `trains.calling_points_json` deserializes into
/// (via `serde_json::from_value` in [`build_journey_stops`], below), so
/// both of that function's sources resolve through the exact same
/// TIPLOC->CRS->name pipeline from here on -- see
/// `queries::list_schedule_calling_points_full_for_train`'s own doc
/// comment (in `queries.rs`) for why this replaced the previous, bespoke
/// `schedule_destination_departures`-based fallback construction.
///
/// `None` for a `kind` this table's own `CHECK (kind IN (...))` constraint
/// should never actually let through -- defensive, not expected to fire on
/// real data, same "tolerate an unexpected shape rather than panic" posture
/// every other pass in this module already has.
fn raw_calling_point_from_full_row(
    row: &queries::ScheduleCallingPointFullRowForTrain,
) -> Option<RawCallingPoint> {
    let kind = match row.kind.as_str() {
        "origin" => schedule_query::CallingPointKind::Origin,
        "intermediate" => schedule_query::CallingPointKind::Intermediate,
        "terminate" => schedule_query::CallingPointKind::Terminate,
        _ => return None,
    };
    Some(RawCallingPoint {
        tiploc: row.tiploc.clone(),
        kind,
        booked_arrival: row.booked_arrival,
        booked_departure: row.booked_departure,
        // `schedule_calling_points_full.day_offset` is a Postgres
        // `SMALLINT` (`i16`); `RawCallingPoint::day_offset` is `u8`. Always
        // a small non-negative value on real data (see
        // `schedule_query::records::CallingPoint::day_offset`'s own doc
        // comment) -- `unwrap_or(0)` degrades a genuinely-impossible
        // negative or oversized value to "same day" rather than panicking.
        day_offset: u8::try_from(row.day_offset).unwrap_or(0),
        platform: row.platform.clone(),
        timetable: RawTimetable {
            public_arrival: row.public_arrival,
            public_departure: row.public_departure,
            working_arrival: row.working_arrival,
            working_departure: row.working_departure,
            working_pass: row.working_pass,
            // The table has no half-minute flags; `working_*` carries them.
            is_half_minute_arrival: false,
            is_half_minute_departure: false,
            can_board: row.can_board,
            can_alight: row.can_alight,
            request_stop: row.request_stop,
        },
    })
}

/// Builds the ordered stop list for `(train_uid, service_date)`, or `None`
/// if neither the primary (`calling_points_json`) nor fallback
/// (`schedule_calling_points_full`, since the 2026-09-23 fix described on
/// `queries::list_calling_point_departures_for_train`'s own doc comment)
/// source has anything -- see the design doc §1 for when this is/isn't
/// called.
///
/// `current_delay_minutes` is the train's current overall delay --
/// `train_current_state.delay_minutes`, the same corrected, TRUST-own-
/// timebase figure `routes::train`'s callers already read off
/// `TrackedTrainState`/`PublicTrainState` for `blend_darwin_eta` and the
/// top-level delay badge -- propagated onto every stop that has no
/// confirmed actual time yet via `apply_delay_estimates`, below.
///
/// `skipped_stations` is the shared `trains` row's own `skipped_stations`
/// column -- Darwin/LDBWS's explicit per-calling-point skip snapshot,
/// captured at pin time and merged in by
/// `data::trains::find_or_create_train_with_schedule_match` (see that
/// column's own migration comment) -- read by both callers
/// (`routes::train::attach_journey_stops`/`_public`) off
/// `TrackedTrainState`/`PublicTrainState` and passed straight through here
/// for `apply_stop_status` to combine with the TRUST-inferred `"PASS"`
/// signal. An empty slice (no `trains` row yet, or a row with no captured
/// snapshot) is a completely ordinary input -- every stop's `stop_status`
/// then depends on the TRUST signal alone, same as before this parameter
/// existed.
///
/// `platform`/`planned_platform` are the shared `trains` row's own captured
/// origin-platform snapshot (`trains.platform`/`planned_platform`, read off
/// `TrackedTrainState`/`PublicTrainState`'s `schedule_platform`/
/// `schedule_planned_platform`) -- applied to the ORIGIN stop only by
/// `apply_origin_platform`, below. Every calling point (origin included)
/// is then overlaid with this train's row on its station's current Darwin
/// departure board, where `poller-ldbws` samples that station and exactly
/// one row is this train, by `stop_board::apply_station_sample_board`.
#[expect(
    clippy::too_many_arguments,
    reason = "each argument is an independent input from the single caller; a struct would only wrap them"
)]
pub async fn build_journey_stops(
    pool: &PgPool,
    trains_id: i64,
    train_uid: &str,
    service_date: NaiveDate,
    calling_points_json: Option<&serde_json::Value>,
    current_delay_minutes: Option<i32>,
    skipped_stations: &[String],
    platform: Option<&str>,
    planned_platform: Option<&str>,
    predicted_late_minutes: Option<i32>,
) -> anyhow::Result<Option<Vec<JourneyStop>>> {
    let request = JourneyStopsRequest {
        trains_id,
        train_uid,
        service_date,
        calling_points_json,
        current_delay_minutes,
        skipped_stations,
        platform,
        planned_platform,
        predicted_late_minutes,
    };
    build_journey_stops_batch(pool, std::slice::from_ref(&request))
        .await?
        .pop()
        .unwrap_or(Ok(None))
}

/// One train's inputs to [`build_journey_stops_batch`]; the fields are
/// [`build_journey_stops`]'s parameters.
#[derive(Debug, Clone, Copy)]
pub struct JourneyStopsRequest<'a> {
    pub trains_id: i64,
    pub train_uid: &'a str,
    pub service_date: NaiveDate,
    pub calling_points_json: Option<&'a serde_json::Value>,
    pub current_delay_minutes: Option<i32>,
    pub skipped_stations: &'a [String],
    pub platform: Option<&'a str>,
    pub planned_platform: Option<&'a str>,
    /// A predicted late start from the incoming train (DS-127,
    /// `ds_store::trains::predicted_start`), at medium or high confidence
    /// only: used for the stop estimates while `current_delay_minutes` is
    /// unknown and the origin's board shows no time of its own, labelled
    /// `estimateSource: "previous-working"`.
    pub predicted_late_minutes: Option<i32>,
}

/// [`build_journey_stops`] for several trains at once, one result per
/// request in the same order (DB2-14). The journey detail route (also
/// served unauthenticated through share links) used to build each leg's
/// stops separately, about four queries per leg. This does one TIPLOC->CRS
/// lookup, one station-name lookup, one movement-event read and one
/// station-sample read for all the legs together (plus, when any board
/// was found, one read of the trains' RSID/operator for the per-stop board
/// overlay, `stop_board`), so a 20-leg journey is four or five round trips
/// instead of about 80. The only per-train query left is
/// the `schedule_calling_points_full` fallback, for a train whose shared
/// row has no `calling_points` yet.
///
/// A failure that belongs to one train (its stored calling points don't
/// parse, or its fallback read fails) is that train's own `Err`, so one bad
/// leg still can't blank the others; a failure of a shared read is the
/// outer `Err`.
///
/// CIF stops only: the live-only fallbacks (`data::live_stops`) are
/// [`build_journey_stops_batch_sourced`]'s.
pub async fn build_journey_stops_batch(
    pool: &PgPool,
    requests: &[JourneyStopsRequest<'_>],
) -> anyhow::Result<Vec<anyhow::Result<Option<Vec<JourneyStop>>>>> {
    Ok(
        build_journey_stops_batch_sourced(pool, requests, LiveStopFallbacks::OFF)
            .await?
            .into_iter()
            .map(|built| built.map(|sourced| sourced.map(|sourced| sourced.stops)))
            .collect(),
    )
}

/// A train's stops and where they came from.
#[derive(Debug, Clone)]
pub struct SourcedStops {
    pub stops: Vec<JourneyStop>,
    pub source: ScheduleSource,
}

/// [`build_journey_stops`] for one train, with its stops' source and the
/// live-only fallbacks `fallbacks` allows (`data::live_stops`).
pub async fn build_journey_stops_sourced(
    pool: &PgPool,
    request: &JourneyStopsRequest<'_>,
    fallbacks: LiveStopFallbacks,
) -> anyhow::Result<Option<SourcedStops>> {
    build_journey_stops_batch_sourced(pool, std::slice::from_ref(request), fallbacks)
        .await?
        .pop()
        .unwrap_or(Ok(None))
}

/// [`build_journey_stops_batch`] with each train's stops' source. A train
/// with no CIF stops gets the live-only fallbacks `fallbacks` allows
/// (`data::live_stops`: Darwin's schedule, else the stops TRUST has
/// reported); [`LiveStopFallbacks::OFF`] is CIF only.
#[expect(
    clippy::too_many_lines,
    reason = "long but linear; splitting it would scatter its shared state across helpers"
)]
pub async fn build_journey_stops_batch_sourced(
    pool: &PgPool,
    requests: &[JourneyStopsRequest<'_>],
    fallbacks: LiveStopFallbacks,
) -> anyhow::Result<Vec<anyhow::Result<Option<SourcedStops>>>> {
    let mut raws: Vec<anyhow::Result<Option<Vec<RawCallingPoint>>>> =
        Vec::with_capacity(requests.len());
    for request in requests {
        let raw: anyhow::Result<Vec<RawCallingPoint>> = match request.calling_points_json {
            Some(json) => serde_json::from_value(json.clone()).map_err(anyhow::Error::from),
            None => queries::list_schedule_calling_points_full_for_train(
                pool,
                request.train_uid,
                request.service_date,
            )
            .await
            .map(|rows| {
                rows.iter()
                    .filter_map(raw_calling_point_from_full_row)
                    .collect()
            }),
        };
        raws.push(raw.map(|raw| (!raw.is_empty()).then_some(raw)));
    }
    // Live-only trains (no CIF stops): Darwin's schedule, else TRUST's
    // reports, when allowed. Its Push Port calls join the overlay's below.
    let mut sources = vec![ScheduleSource::Cif; requests.len()];
    let fallback_darwin_calls =
        crate::data::live_stops::fill_fallbacks(pool, requests, &mut raws, &mut sources, fallbacks)
            .await;

    // `tiploc_key`, not the raw stored value, on BOTH sides -- see that
    // function's own doc comment for the padding bug this closes. Shared
    // by both sources above (`trains.calling_points_json`'s own
    // `RawCallingPoint` shape, and `schedule_calling_points_full`'s,
    // converted to the identical shape by `raw_calling_point_from_full_row`)
    // -- the two now resolve through the exact same TIPLOC->CRS->name
    // pipeline, which is the whole point of the 2026-09-23 fallback-source
    // fix (see `queries::list_calling_point_departures_for_train`'s own
    // doc comment for the "missing" vs "unresolved" inconsistency this
    // closes).
    let mut tiplocs: Vec<String> = raws
        .iter()
        .flatten()
        .flatten()
        .flatten()
        .map(|cp| tiploc_key(&cp.tiploc))
        .collect();
    tiplocs.sort();
    tiplocs.dedup();
    let tiploc_to_crs = queries::crs_for_tiplocs_batch(pool, &tiplocs).await?;
    let locations = crate::data::tiploc_locations::locations_for_tiplocs(pool, &tiplocs).await?;

    let mut built: Vec<anyhow::Result<Option<Vec<JourneyStop>>>> = requests
        .iter()
        .zip(raws)
        .map(|(request, raw)| {
            raw.map(|raw| {
                let stops =
                    stops_from_calling_points(raw.as_ref()?, &tiploc_to_crs, request.service_date);
                (!stops.is_empty()).then_some(stops)
            })
        })
        .collect();
    if !built.iter().any(|stops| matches!(stops, Ok(Some(_)))) {
        return Ok(with_sources(built, &sources));
    }

    // Station names and current boards, batched over every distinct CRS
    // any of these stop lists has.
    let mut stop_crs: Vec<String> = built
        .iter()
        .flatten()
        .flatten()
        .flatten()
        .filter_map(|stop| stop.crs.clone())
        .collect();
    stop_crs.sort();
    stop_crs.dedup();
    let names = queries::station_names_for_crs_batch(pool, &stop_crs).await?;

    // Live overlay: every train's movement events in one read.
    let mut trains_ids: Vec<i64> = requests
        .iter()
        .zip(&built)
        .filter(|(_, stops)| matches!(stops, Ok(Some(_))))
        .map(|(request, _)| request.trains_id)
        .collect();
    trains_ids.sort_unstable();
    trains_ids.dedup();
    let events = movement_events_for_trains(pool, &trains_ids).await?;

    // Every calling point's own CURRENT departure board, plus any board
    // covering a departing stop's TIPLOC (a sub-CRS stop such as PADTLL ->
    // PDX), in one query, for `stop_board`'s board-and-platform overlay.
    let mut departing_tiplocs: Vec<String> = built
        .iter()
        .flatten()
        .flatten()
        .flatten()
        .filter(|stop| stop.timetable.working_minute_departure.is_some())
        .filter_map(|stop| stop.tiploc.clone())
        .collect();
    departing_tiplocs.sort();
    departing_tiplocs.dedup();
    let board_rows =
        queries::station_samples_for_crs_or_tiplocs(pool, &stop_crs, &departing_tiplocs).await?;
    // The tracked-stop lane's boards for these trains (DS-127), tried
    // before the general samples.
    let tracked_rows = {
        let mut trains: Vec<(String, NaiveDate)> = requests
            .iter()
            .zip(&built)
            .filter(|(_, stops)| matches!(stops, Ok(Some(_))))
            .map(|(request, _)| (request.train_uid.to_string(), request.service_date))
            .collect();
        trains.sort();
        trains.dedup();
        crate::data::stop_board::tracked_boards_for_trains(pool, &trains).await?
    };
    // And their alighting stops' arrival boards (DS-152).
    let tracked_arrivals = {
        let mut trains: Vec<(String, NaiveDate)> = requests
            .iter()
            .zip(&built)
            .filter(|(_, stops)| matches!(stops, Ok(Some(_))))
            .map(|(request, _)| (request.train_uid.to_string(), request.service_date))
            .collect();
        trains.sort();
        trains.dedup();
        crate::data::stop_board::tracked_arrivals_for_trains(pool, &trains).await?
    };
    let board_index = crate::data::stop_board::BoardIndex::with_tracked(&board_rows, &tracked_rows)
        .with_tracked_arrivals(&tracked_arrivals);
    // The train's own RSID and operator, only when there is a board to
    // match against.
    let board_keys = if board_index.is_empty() {
        HashMap::new()
    } else {
        let mut trains: Vec<(String, NaiveDate)> = requests
            .iter()
            .zip(&built)
            .filter(|(_, stops)| matches!(stops, Ok(Some(_))))
            .map(|(request, _)| (request.train_uid.to_string(), request.service_date))
            .collect();
        trains.sort();
        trains.dedup();
        crate::data::stop_board::board_keys_for_trains(pool, &trains).await?
    };
    // Each train's previous working's arrival platform (DS-180), for the
    // origin's pre-departure confirmation, in one query.
    let previous_working = {
        let mut trains: Vec<(String, NaiveDate)> = requests
            .iter()
            .zip(&built)
            .filter(|(_, stops)| matches!(stops, Ok(Some(_))))
            .map(|(request, _)| (request.train_uid.to_string(), request.service_date))
            .collect();
        trains.sort();
        trains.dedup();
        crate::data::platform_confirmation::previous_working_arrivals(pool, &trains).await?
    };
    // The Darwin Push Port's locations for these trains (DS-152); empty
    // while darwin-relay is off.
    let darwin_calls = {
        let mut trains: Vec<(String, NaiveDate)> = requests
            .iter()
            .zip(&built)
            .filter(|(_, stops)| matches!(stops, Ok(Some(_))))
            .map(|(request, _)| (request.train_uid.to_string(), request.service_date))
            .collect();
        trains.sort();
        trains.dedup();
        let mut calls = ds_store::darwin::calls_for_trains(pool, &trains).await?;
        for (key, fallback) in fallback_darwin_calls {
            calls.entry(key).or_insert(fallback);
        }
        calls
    };
    let now = Utc::now();

    for (request, stops) in requests.iter().zip(built.iter_mut()) {
        let Ok(Some(stops)) = stops else {
            continue;
        };
        apply_station_names(stops, &names);
        apply_locations(stops, &locations);
        overlay_movement_events(
            stops,
            events
                .get(&request.trains_id)
                .map(Vec::as_slice)
                .unwrap_or_default(),
        );
        apply_stop_status(stops, request.skipped_stations);
        apply_origin_platform(stops, request.platform, request.planned_platform);
        // One board match per stop feeds both `board` and the platform
        // fields. Deliberately after `apply_origin_platform`: a live board
        // row is fresher than the origin's pin-time snapshot, so it wins.
        crate::data::stop_board::apply_station_sample_board_for_train(
            stops,
            &board_index,
            board_keys
                .get(&(request.train_uid.to_string(), request.service_date))
                .unwrap_or(&crate::data::stop_board::TrainBoardKeys::default()),
            Some((request.train_uid, request.service_date)),
            now,
        );
        // After the board match: a board showing another platform vetoes it.
        crate::data::platform_confirmation::apply_previous_working_platform(
            stops,
            previous_working.get(&(request.train_uid.to_string(), request.service_date)),
            now,
        );
        // The Push Port (DS-152): every stop Darwin knows, with its
        // confirmed and suppressed flags. After the board match, whose
        // older rows it replaces.
        if let Some(calls) =
            darwin_calls.get(&(request.train_uid.to_string(), request.service_date))
        {
            crate::data::pushport_platform::apply_pushport_platforms(stops, calls);
        }
        apply_platform_basis(stops);
        match request.current_delay_minutes {
            Some(delay) => apply_delay_estimates(stops, Some(delay)),
            None => apply_predicted_start_estimates(stops, request.predicted_late_minutes),
        }
    }

    Ok(with_sources(built, &sources))
}

fn with_sources(
    built: Vec<anyhow::Result<Option<Vec<JourneyStop>>>>,
    sources: &[ScheduleSource],
) -> Vec<anyhow::Result<Option<SourcedStops>>> {
    built
        .into_iter()
        .zip(sources)
        .map(|(built, &source)| {
            built.map(|stops| stops.map(|stops| SourcedStops { stops, source }))
        })
        .collect()
}

/// `queries::movement_events_for_train` for several trains in one query,
/// grouped by `trains_id`, each group in the same `received_at, id` order.
pub(crate) async fn movement_events_for_trains(
    pool: &PgPool,
    trains_ids: &[i64],
) -> anyhow::Result<HashMap<i64, Vec<queries::MovementEventRow>>> {
    #[derive(sqlx::FromRow)]
    struct Row {
        trains_id: i64,
        #[sqlx(flatten)]
        event: queries::MovementEventRow,
    }
    if trains_ids.is_empty() {
        return Ok(HashMap::new());
    }
    let rows = sqlx::query_as::<_, Row>(
        "SELECT trains_id, UPPER(loc_crs) AS loc_crs, event_type, \
                planned_timestamp, actual_timestamp, variation_status, gbtt_timestamp, platform \
         FROM train_movement_events \
         WHERE trains_id = ANY($1) AND loc_crs IS NOT NULL \
         ORDER BY trains_id, received_at ASC, id ASC",
    )
    .bind(trains_ids)
    .fetch_all(pool)
    .await?;
    let mut grouped: HashMap<i64, Vec<queries::MovementEventRow>> = HashMap::new();
    for row in rows {
        grouped.entry(row.trains_id).or_default().push(row.event);
    }
    Ok(grouped)
}

/// A train's stops in order, with everything reported about its calls, for
/// `leg_visit`: built as [`build_journey_stops_batch`] builds them, but with
/// nothing overlaid.
#[derive(Debug, Clone, Default)]
pub(crate) struct TrainCalls {
    pub stops: Vec<JourneyStop>,
    /// The stops stored when the train was first tracked, when `stops` are
    /// the published ones: what a time picked before a retiming refers to.
    pub stored: Vec<JourneyStop>,
    /// Oldest received first.
    pub events: Vec<queries::MovementEventRow>,
    /// Darwin's cancelled calls, captured when the train was pinned.
    pub skipped_stations: Vec<String>,
    /// The Push Port's calls (empty while darwin-relay is off).
    pub darwin: Vec<ds_store::darwin::DarwinCall>,
}

#[derive(sqlx::FromRow)]
struct TrainCallsRow {
    id: i64,
    train_uid: Option<String>,
    service_date: NaiveDate,
    calling_points: Option<serde_json::Value>,
    skipped_stations: Option<Vec<String>>,
}

#[derive(sqlx::FromRow)]
struct FullCallRow {
    uid: String,
    service_date: NaiveDate,
    #[sqlx(flatten)]
    call: queries::ScheduleCallingPointFullRowForTrain,
}

/// Of these `(trains.id, CRS)` pairs, the trains that may call more than once
/// at that station, by the published or the stored timetable. A cheap filter
/// before the calls themselves are read: a TIPLOC counts for any station it
/// is listed under, so it can only name too many.
pub(crate) async fn trains_calling_twice(
    pool: &PgPool,
    ends: &[(i64, String)],
) -> anyhow::Result<Vec<i64>> {
    if ends.is_empty() {
        return Ok(Vec::new());
    }
    let (ids, crs): (Vec<i64>, Vec<String>) = ends.iter().cloned().unzip();
    Ok(sqlx::query_scalar(
        "WITH ends AS ( \
             SELECT DISTINCT * FROM UNNEST($1::bigint[], $2::text[]) AS e(id, crs) \
         ), codes AS MATERIALIZED ( \
             SELECT DISTINCT UPPER(m.crs) AS crs, m.tiploc FROM ( \
                 SELECT crs, tiploc FROM tiploc_crs \
                 UNION ALL SELECT crs, tiploc FROM stanox_crs \
                 UNION ALL SELECT crs, tiploc FROM corpus_tiploc_crs WHERE $3 \
             ) m WHERE UPPER(m.crs) = ANY($2) \
         ) \
         SELECT DISTINCT t.id FROM ends e JOIN trains t ON t.id = e.id \
         WHERE (SELECT COUNT(*) FROM schedule_calling_points_full c \
                 WHERE c.uid = t.train_uid AND c.service_date = t.service_date \
                   AND c.working_pass IS NULL \
                   AND UPPER(TRIM(c.tiploc)) IN \
                       (SELECT k.tiploc FROM codes k WHERE k.crs = e.crs)) > 1 \
            OR (SELECT COUNT(*) FROM jsonb_array_elements( \
                    CASE WHEN jsonb_typeof(t.calling_points) = 'array' \
                         THEN t.calling_points ELSE '[]'::jsonb END) p \
                 WHERE UPPER(TRIM(p->>'tiploc')) IN \
                       (SELECT k.tiploc FROM codes k WHERE k.crs = e.crs)) > 1",
    )
    .bind(&ids)
    .bind(&crs)
    .bind(crate::data::corpus_crosswalk::fallback_enabled())
    .fetch_all(pool)
    .await?)
}

/// The published calls of these trains, by UID and date, in stopping order.
async fn published_calling_points(
    executor: impl sqlx::PgExecutor<'_>,
    trains: impl IntoIterator<Item = (String, NaiveDate)>,
) -> anyhow::Result<HashMap<(String, NaiveDate), Vec<RawCallingPoint>>> {
    let (uids, dates): (Vec<String>, Vec<NaiveDate>) = trains.into_iter().unzip();
    let mut published: HashMap<(String, NaiveDate), Vec<RawCallingPoint>> = HashMap::new();
    if uids.is_empty() {
        return Ok(published);
    }
    let rows: Vec<FullCallRow> = sqlx::query_as(
        "SELECT c.uid, c.service_date, c.tiploc, c.kind, c.booked_arrival, c.booked_departure, \
                c.day_offset, c.platform, c.public_arrival, c.public_departure, \
                c.working_arrival, c.working_departure, c.working_pass, \
                c.can_board, c.can_alight, c.request_stop \
         FROM schedule_calling_points_full c \
         JOIN (SELECT DISTINCT * FROM UNNEST($1::text[], $2::date[])) AS k(uid, service_date) \
           ON c.uid = k.uid AND c.service_date = k.service_date \
         ORDER BY c.service_date, c.uid, c.seq",
    )
    .bind(&uids)
    .bind(&dates)
    .fetch_all(executor)
    .await?;
    for row in rows {
        if let Some(point) = raw_calling_point_from_full_row(&row.call) {
            published
                .entry((row.uid, row.service_date))
                .or_default()
                .push(point);
        }
    }
    Ok(published)
}

/// Train `train_uid`'s stops on `service_date` by the published timetable,
/// with nothing overlaid; empty when none is held.
pub(crate) async fn published_stops(
    pool: &PgPool,
    train_uid: &str,
    service_date: NaiveDate,
) -> anyhow::Result<Vec<JourneyStop>> {
    let key = (train_uid.to_string(), service_date);
    let raw = published_calling_points(pool, [key.clone()])
        .await?
        .remove(&key)
        .unwrap_or_default();
    if raw.is_empty() {
        return Ok(Vec::new());
    }
    let mut tiplocs: Vec<String> = raw.iter().map(|point| tiploc_key(&point.tiploc)).collect();
    tiplocs.sort();
    tiplocs.dedup();
    let crosswalk = queries::crs_for_tiplocs_batch(pool, &tiplocs).await?;
    Ok(stops_from_calling_points(&raw, &crosswalk, service_date))
}

/// A train's stops in order and nothing reported: [`TrainCalls`]' `stops` and
/// `stored`.
#[derive(Debug, Clone, Default)]
pub(crate) struct HeldCalls {
    pub stops: Vec<JourneyStop>,
    pub stored: Vec<JourneyStop>,
}

/// [`HeldCalls`] of one train, as [`calls_for_trains`] reads them, on a
/// connection: for a caller inside a transaction, which must not take a second
/// one from the pool. Empty for a train with no timetable.
pub(crate) async fn held_calls(
    conn: &mut sqlx::PgConnection,
    trains_id: i64,
) -> anyhow::Result<HeldCalls> {
    let row: Option<TrainCallsRow> = sqlx::query_as(
        "SELECT id, train_uid, service_date, calling_points, skipped_stations \
         FROM trains WHERE id = $1",
    )
    .bind(trains_id)
    .fetch_optional(&mut *conn)
    .await?;
    let Some(row) = row else {
        return Ok(HeldCalls::default());
    };
    let stored: Vec<RawCallingPoint> = row
        .calling_points
        .and_then(|stored| serde_json::from_value(stored).ok())
        .unwrap_or_default();
    let published =
        published_calling_points(&mut *conn, row.train_uid.map(|uid| (uid, row.service_date)))
            .await?
            .into_values()
            .next();
    let mut tiplocs: Vec<String> = published
        .iter()
        .flatten()
        .chain(&stored)
        .map(|point| tiploc_key(&point.tiploc))
        .collect();
    tiplocs.sort();
    tiplocs.dedup();
    // `queries::crs_for_tiplocs_batch`'s order, which takes only a pool.
    let crosswalk: HashMap<String, String> = sqlx::query_as::<_, (String, String)>(
        "SELECT DISTINCT ON (tiploc) tiploc, UPPER(crs) FROM ( \
             SELECT tiploc, crs, 1 AS priority FROM tiploc_crs WHERE tiploc = ANY($1) \
             UNION ALL \
             SELECT tiploc, crs, 2 AS priority FROM stanox_crs WHERE tiploc = ANY($1) \
             UNION ALL \
             SELECT tiploc, crs, 3 AS priority FROM corpus_tiploc_crs \
              WHERE $2 AND tiploc = ANY($1) \
         ) merged \
         ORDER BY tiploc, priority",
    )
    .bind(&tiplocs)
    .bind(crate::data::corpus_crosswalk::fallback_enabled())
    .fetch_all(&mut *conn)
    .await?
    .into_iter()
    .collect();
    let stops =
        |raw: &[RawCallingPoint]| stops_from_calling_points(raw, &crosswalk, row.service_date);
    let stored = stops(&stored);
    Ok(match published {
        Some(published) => HeldCalls {
            stops: stops(&published),
            stored,
        },
        None => HeldCalls {
            stops: stored,
            stored: Vec::new(),
        },
    })
}

/// [`TrainCalls`] for the trains of `trains_ids` that `wanted` picks from
/// their stops. The published timetable's calls where it is held, else the
/// ones stored with the train, which are never updated after a retiming. A
/// train with neither (or ones that don't parse) is left out. The reports are read only for the
/// trains picked.
pub(crate) async fn calls_for_trains(
    pool: &PgPool,
    trains_ids: &[i64],
    wanted: impl Fn(i64, &[JourneyStop]) -> bool,
) -> anyhow::Result<HashMap<i64, TrainCalls>> {
    let mut ids = trains_ids.to_vec();
    ids.sort_unstable();
    ids.dedup();
    if ids.is_empty() {
        return Ok(HashMap::new());
    }
    let rows: Vec<TrainCallsRow> = sqlx::query_as(
        "SELECT id, train_uid, service_date, calling_points, skipped_stations \
         FROM trains WHERE id = ANY($1)",
    )
    .bind(&ids)
    .fetch_all(pool)
    .await?;
    let published = published_calling_points(
        pool,
        rows.iter()
            .filter_map(|row| Some((row.train_uid.clone()?, row.service_date))),
    )
    .await?;
    let timetabled: Vec<(TrainCallsRow, Vec<RawCallingPoint>, Vec<RawCallingPoint>)> = rows
        .into_iter()
        .filter_map(|mut row| {
            let stored = row.calling_points.take();
            let current = row
                .train_uid
                .clone()
                .and_then(|uid| published.get(&(uid, row.service_date)).cloned());
            let stored: Option<Vec<RawCallingPoint>> =
                stored.and_then(|stored| serde_json::from_value(stored).ok());
            Some(match current {
                Some(calls) => (row, calls, stored.unwrap_or_default()),
                None => (row, stored?, Vec::new()),
            })
        })
        .collect();
    let mut tiplocs: Vec<String> = timetabled
        .iter()
        .flat_map(|(_, raw, stored)| raw.iter().chain(stored))
        .map(|point| tiploc_key(&point.tiploc))
        .collect();
    tiplocs.sort();
    tiplocs.dedup();
    if tiplocs.is_empty() {
        return Ok(HashMap::new());
    }
    let crosswalk = queries::crs_for_tiplocs_batch(pool, &tiplocs).await?;
    let mut picked: Vec<(TrainCallsRow, Vec<JourneyStop>, Vec<JourneyStop>)> = Vec::new();
    for (row, raw, stored) in timetabled {
        let stops = stops_from_calling_points(&raw, &crosswalk, row.service_date);
        if wanted(row.id, &stops) {
            let stored = stops_from_calling_points(&stored, &crosswalk, row.service_date);
            picked.push((row, stops, stored));
        }
    }
    let picked_ids: Vec<i64> = picked.iter().map(|(row, ..)| row.id).collect();
    let mut events = movement_events_for_trains(pool, &picked_ids).await?;
    let keys: Vec<(String, NaiveDate)> = picked
        .iter()
        .filter_map(|(row, ..)| Some((row.train_uid.clone()?, row.service_date)))
        .collect();
    let darwin = ds_store::darwin::calls_for_trains(pool, &keys).await?;
    Ok(picked
        .into_iter()
        .map(|(row, stops, stored)| {
            let calls = TrainCalls {
                stops,
                stored,
                events: events.remove(&row.id).unwrap_or_default(),
                skipped_stations: row.skipped_stations.unwrap_or_default(),
                darwin: row
                    .train_uid
                    .and_then(|uid| darwin.get(&(uid, row.service_date)).cloned())
                    .unwrap_or_default(),
            };
            (row.id, calls)
        })
        .collect())
}

/// The delay `event`, a report of `stop`'s own call, measures: TRUST's own times
/// against each other. See [`overlay_movement_events`] for why.
pub(crate) fn reported_stop_delay(
    stop: &JourneyStop,
    event: &queries::MovementEventRow,
) -> Option<common::public_delay::MeasuredDelay> {
    let public_gap = match event.event_type.as_deref() {
        Some("ARRIVAL") => stop
            .timetable
            .public_arrival
            .zip(stop.timetable.working_arrival),
        Some("DEPARTURE") => stop
            .timetable
            .public_departure
            .zip(stop.timetable.working_departure),
        _ => None,
    }
    .map(|(public, working)| public - working);
    common::public_delay::reported_delay_with_gap(
        common::public_delay::Reported {
            actual: event.actual_timestamp?,
            planned: event.planned_timestamp,
            gbtt: event.gbtt_timestamp,
        },
        public_gap,
    )
}

/// Merges the train's reported movement events onto its ordered stop list
/// (design doc §3.3) -- split out of [`build_journey_stops`] so the merge
/// itself is a pure, directly-testable function of its two arguments, with
/// no database in the way.
///
/// `assign_events_to_stops` decides WHICH stop each event belongs to, by
/// position in the journey rather than by CRS identity; this then applies
/// at most one event per stop, exactly as the CRS-keyed version did. The
/// stop's reported platform comes from its whole visit
/// (`platform_confirmation::reported_platform`, DS-180).
pub(crate) fn overlay_movement_events(
    stops: &mut [JourneyStop],
    events: &[queries::MovementEventRow],
) {
    let assignment = assign_visits_to_stops(stops, events);

    for (index, stop) in stops.iter_mut().enumerate() {
        let Some(visit) = assignment[index].as_ref() else {
            continue;
        };
        let event = &events[visit.winner];
        stop.platform_evidence =
            crate::data::platform_confirmation::reported_platform(events, &visit.members);
        stop.last_event_type.clone_from(&event.event_type);
        stop.variation_status.clone_from(&event.variation_status);

        // TRUST's planned time fills a booked time the schedule left blank,
        // except at a passing point: there the blank IS the schedule saying
        // "no stop here". Backfilling it made a passed location look like a
        // booked call once the train had gone by -- the stop list (which
        // hides a row with no booked time) showed it, and
        // `apply_stop_status` treated it as a booked stop. The actual times
        // and the delay below are still set: they are the train's progress.
        let passing_point = stop.timetable.passing_point;
        let backfill = |booked: Option<DateTime<Utc>>| {
            if passing_point {
                booked
            } else {
                booked.or(event.planned_timestamp)
            }
        };

        match event.event_type.as_deref() {
            Some("ARRIVAL") => {
                stop.actual_arrival = event.actual_timestamp;
                stop.actual_arrival_is_actual = event.actual_timestamp.is_some();
                stop.timetable.working_minute_arrival =
                    backfill(stop.timetable.working_minute_arrival);
            }
            Some("DEPARTURE") => {
                stop.actual_departure = event.actual_timestamp;
                stop.actual_departure_is_actual = event.actual_timestamp.is_some();
                // The train arrived before it left: keep the visit's own
                // arrival actual (DS-638), the latest received one. Only the
                // actual time and its flag; which report wins, the delay and
                // `last_event_type` stay on the departure.
                let arrival = visit
                    .members
                    .iter()
                    .copied()
                    .filter(|&member| {
                        events[member].event_type.as_deref() == Some("ARRIVAL")
                            && events[member].actual_timestamp.is_some()
                    })
                    .max();
                if let Some(arrival) = arrival {
                    stop.actual_arrival = events[arrival].actual_timestamp;
                    stop.actual_arrival_is_actual = true;
                }
                stop.timetable.working_minute_departure =
                    backfill(stop.timetable.working_minute_departure);
            }
            Some("PASS") => {
                // A PASS at a genuine BOOKED calling point (`Intermediate`,
                // with both a scheduled arrival AND departure -- the CIF
                // `LI` shape a real public stop has, per
                // `schedule_query::records::CallingPoint`'s own doc comment)
                // means the train ran through WITHOUT calling: TRUST is
                // reporting that this booked stop did not happen, not that
                // it happened at this instant. Writing `event.actual_timestamp`
                // into `actual_arrival`/`actual_departure` here used to make
                // that render identically to a real completed stop
                // (`frontend/components/JourneyTimeline.tsx`'s
                // `JourneyStopRow`: `reached = actual !== null`) -- a false
                // "the train stopped and picked up/set down here" signal.
                // `last_event_type` below is still set to `"PASS"`
                // unconditionally, so that fact is never lost -- a follow-up
                // is expected to render a distinct "Skipped" state off it.
                //
                // Every other shape reaching this branch -- `Origin`/
                // `Terminate` (no two-sided booked stop to begin with; see
                // `CallingPointKind`'s own doc comment) or an `Intermediate`
                // entry missing one/both scheduled times (a CIF timing point
                // with blank public times, i.e. never actually a public
                // calling point per `schedule_query::parse::parse_calling_point`)
                // -- keeps the old behavior unchanged: there is no real
                // "booked but skipped" stop being misrepresented there.
                let booked_calling_point = stop.kind
                    == Some(schedule_query::CallingPointKind::Intermediate)
                    && stop.timetable.working_minute_arrival.is_some()
                    && stop.timetable.working_minute_departure.is_some();
                if !booked_calling_point {
                    stop.actual_arrival = event.actual_timestamp;
                    stop.actual_departure = event.actual_timestamp;
                    stop.actual_arrival_is_actual = event.actual_timestamp.is_some();
                    stop.actual_departure_is_actual = event.actual_timestamp.is_some();
                }
                stop.timetable.working_minute_arrival =
                    backfill(stop.timetable.working_minute_arrival);
                stop.timetable.working_minute_departure =
                    backfill(stop.timetable.working_minute_departure);
            }
            _ => {}
        }

        // Delay is measured from THIS movement event's own TRUST fields --
        // `actual_timestamp` against its own `gbtt_timestamp` (the public
        // time) or `planned_timestamp` (the working time), all off the SAME
        // `train_movement_events` row -- never against
        // `stop.timetable.working_minute_*` or the
        // `timetable.public_*` instants, which come from a completely
        // different pipeline: the CIF timetable, correctly BST-converted via
        // `london_to_utc`. The real TRUST `TRAIN_MVT_ALL_TOC`
        // feed has been observed delivering its timestamps all skewed by the
        // same amount vs true UTC (an upstream feed issue, outside this
        // codebase; see `common::trust_timestamp`). Diffing TRUST's own
        // fields against EACH OTHER cancels that skew out, exactly as
        // `trust-consumer`'s own top-level `delay_minutes` does -- positive
        // means late. Diffing TRUST's `actual` against a CIF-derived time
        // instead mixes two independent timestamp bases and, under that
        // skew, manufactures a bogus ~1 hour "late" (see this fix's own
        // regression tests).
        //
        // The baseline is the PUBLIC time (design doc §9 decision 2): TRUST's
        // `gbtt_timestamp` when it sent one, else `planned_timestamp` moved
        // by the schedule's own `public - working` gap at this call (both
        // halves CIF, so still no cross-basis diff), else the working time
        // itself -- `common::public_delay::reported_delay_with_gap`, which
        // also records which one was used in `delay_basis`.
        //
        // If this event has neither a public nor a `planned_timestamp`
        // (some TRUST messages omit it), `delay_minutes` is `None` -- "delay
        // unknown" -- rather than falling back to a CIF-derived time, which
        // would silently reintroduce the cross-basis bug above.
        //
        // Guarded like every other TRUST delay (M11 sibling, 2026-10-01): a
        // corrupt timestamp more than a day out is "delay unknown", not a
        // delay of thousands of minutes shown to the user.
        let measured = reported_stop_delay(stop, event);
        stop.delay_minutes = measured.map(|d| d.minutes);
        stop.delay_basis = measured.map(|d| d.basis);
    }
}

/// Computes each stop's [`StopStatus`] (and, for a skipped one, its
/// [`SkipSource`]) -- the planned follow-up `overlay_movement_events`'s own
/// `"PASS"` doc comment points at. Run AFTER `overlay_movement_events`
/// (needs its `last_event_type`/`actual_arrival`/`actual_departure`), given
/// the train's own captured Darwin `skipped_stations` snapshot (see
/// `build_journey_stops`'s own doc comment for where that comes from).
///
/// Uses the EXACT SAME `booked_calling_point` gate as
/// `overlay_movement_events`'s own `"PASS"` arm -- an `Intermediate` stop
/// with both a scheduled arrival AND departure -- so the two functions can
/// never disagree about which stops this distinction even applies to.
/// Every other stop is left at `StopStatus::Unknown` (`skip_source: None`),
/// the value every freshly-built `JourneyStop` already carries.
///
/// `delay_minutes` DECISION: a skipped stop's `delay_minutes` -- when the
/// TRUST `PASS` event populated it (`overlay_movement_events`'s own comment
/// explains why it's diffed off that event's own two fields) -- is cleared
/// to `None` here. It measures how late that PASS instant was against ITS
/// OWN planned time, which is not a delay any passenger experienced AT this
/// stop -- no one boarded or alighted here at all -- so showing "+6m late"
/// next to a "did not stop here" badge would read as contradictory noise,
/// not useful information. The train's overall delay is still visible
/// everywhere else on the page (the top-level delay badge, and every OTHER
/// stop's own `delay_minutes`/`estimated_*`); this only suppresses the one
/// number that would be misleading in THIS stop's context. A Darwin-only
/// skip (no TRUST event at all yet) already has `delay_minutes: None` from
/// `overlay_movement_events` never having run for this stop, so this is a
/// no-op for that case -- stated explicitly here so it isn't mistaken for
/// an oversight.
pub(crate) fn apply_stop_status(stops: &mut [JourneyStop], skipped_stations: &[String]) {
    for stop in stops.iter_mut() {
        stop.skip_source = None;

        let booked_calling_point = stop.kind
            == Some(schedule_query::CallingPointKind::Intermediate)
            && stop.timetable.working_minute_arrival.is_some()
            && stop.timetable.working_minute_departure.is_some();
        if !booked_calling_point {
            stop.stop_status = StopStatus::Unknown;
            continue;
        }

        let trust_pass = stop.last_event_type.as_deref() == Some("PASS");
        let darwin_skip = stop
            .crs
            .as_deref()
            .is_some_and(|crs| skipped_stations.iter().any(|s| s.eq_ignore_ascii_case(crs)));

        stop.stop_status = match (trust_pass, darwin_skip) {
            (true, true) => {
                stop.skip_source = Some(SkipSource::Both);
                StopStatus::Skipped
            }
            (true, false) => {
                stop.skip_source = Some(SkipSource::Trust);
                StopStatus::Skipped
            }
            // A confirmed live call always wins over a Darwin-only skip
            // signal: Darwin's `skipped_stations` is a prediction captured
            // once at pin time and never refreshed (see `build_journey_stops`'s
            // doc comment), so if TRUST has since confirmed a genuine
            // ARRIVAL/DEPARTURE here, that stale prediction must not override
            // it. This arm is checked before `(false, true)` below so it
            // takes priority regardless of `darwin_skip`.
            (false, _) if stop.actual_arrival.is_some() || stop.actual_departure.is_some() => {
                StopStatus::Called
            }
            (false, true) => {
                stop.skip_source = Some(SkipSource::Darwin);
                StopStatus::Skipped
            }
            (false, false) => StopStatus::Scheduled,
        };

        if stop.stop_status == StopStatus::Skipped {
            stop.delay_minutes = None;
            stop.delay_basis = None;
        }
    }
}

/// Attaches the shared `trains` row's captured origin-platform snapshot
/// (`trains.platform`/`planned_platform`, see `build_journey_stops`'s own
/// `platform`/`planned_platform` params) to the ORIGIN calling point only.
/// Every other stop's platform can only come from that stop's OWN station
/// board -- Darwin/LDBWS never reports a per-calling-point platform for the
/// rest of a route (`poller-ldbws/src/schema.rs`'s `RdmCallingPoint`
/// carries no platform field) -- which is
/// `stop_board::apply_station_sample_board`'s job, run after this one.
///
/// A no-op when `platform` is `None` (nothing was ever captured, e.g. a
/// CIF-picker/manual-entry pin, or an NR-primary subscription with no
/// departure-board pin at all) -- every stop is simply left as it already
/// is. Matches ONLY the FIRST stop whose `kind` is
/// [`schedule_query::CallingPointKind::Origin`] (there is at most one by
/// construction, but `.find` rather than asserting that, for the same
/// defensive reason every other pass in this module tolerates an
/// unexpected shape rather than panicking on it).
fn apply_origin_platform(
    stops: &mut [JourneyStop],
    platform: Option<&str>,
    planned_platform: Option<&str>,
) {
    let Some(platform) = platform else {
        return;
    };
    let Some(origin) = stops
        .iter_mut()
        .find(|stop| stop.kind == Some(schedule_query::CallingPointKind::Origin))
    else {
        return;
    };
    origin.platform = Some(platform.to_string());
    origin.planned_platform = planned_platform.map(str::to_string);
    // Mirrors `api::render::station_departure_json`'s identical derivation
    // for `StationDeparture` -- see that function's own comment.
    origin.platform_changed =
        origin.planned_platform.is_some() && origin.planned_platform.as_deref() != Some(platform);
    origin.platform_status = Some(PlatformStatus::Active);
}

/// The instant a movement event actually describes -- its reported
/// `actual_timestamp`, falling back to the booked `planned_timestamp` when
/// TRUST sent no actual one. Used only to group and order a train's own
/// events among themselves (see `assign_events_to_stops`), never compared
/// against a CIF-derived scheduled time: both fields come off the same
/// TRUST row, so the uniform feed-wide clock skew the per-stop
/// `delay_minutes` overlay documents at length cancels out of any
/// event-to-event comparison and cannot mis-order two events of one train.
fn event_instant(event: &queries::MovementEventRow) -> Option<DateTime<Utc>> {
    event.actual_timestamp.or(event.planned_timestamp)
}

/// Floor for the schedule-derived [`revisit_gap`] -- longer than any
/// station dwell, so an arrival and its own departure always read as one
/// visit even where the schedule puts two calls implausibly close together.
const MIN_REVISIT_GAP: Duration = Duration::minutes(5);

/// [`revisit_gap`] for a stop list whose scheduled times can't supply one.
const DEFAULT_REVISIT_GAP: Duration = Duration::minutes(30);

/// Decides WHICH stop each reported movement event belongs to, returning
/// one `Option<event index>` per stop, positionally (`assignment[i]` is the
/// event `stops[i]` should display, if any).
///
/// THE BUG THIS EXISTS FOR. The original overlay keyed events by CRS alone
/// -- `HashMap<String /* UPPER(crs) */, MovementEventRow>` fed by a
/// `DISTINCT ON (UPPER(loc_crs))` query -- so a station a journey calls at
/// more than once had its single latest-reported event copied onto EVERY
/// one of those calls. The design doc named that and deferred it (§5
/// Decision 2, "a real but rare CIF anomaly"); it is in fact the normal
/// shape of every circular service. On South Western Railway's Kingston
/// Loop (train L82877, 2026-09-14: London Waterloo 07:27 round via
/// Kingston and Richmond, terminating back at London Waterloo 08:46) the
/// terminus ARRIVAL was smeared back onto the ORIGIN row, which then
/// claimed the train had "arrived" at its own starting point at 08:49 and
/// left no departure recorded there at all. In the other direction it is
/// worse: while such a train is still out on the loop, the origin's
/// DEPARTURE lands on the TERMINUS row too, so `JourneyProgress`'s
/// `lastReachedIndex` (which scans from the end for any confirmed time)
/// jumps the "you are here" marker straight to the final stop the instant
/// the train leaves, and any "has it finished?" check reading the final
/// stop would agree with it.
///
/// THE RULE, in two phases.
///
/// *Phase one -- group each CRS's events into VISITS.* All the reports for
/// one call at one station cluster tightly in time (an arrival and the
/// departure a minute or two later, plus any redelivery or corrected copy
/// of either); two separate calls at the same station are a whole leg of
/// the journey apart. So a station's events are ordered by their own TRUST
/// timestamps and cut into visits wherever the gap between consecutive
/// reports reaches `revisit_gap` -- half the shortest interval the SCHEDULE
/// itself puts between two calls there, which is derived per CRS rather
/// than guessed, and only falls back to `DEFAULT_REVISIT_GAP` when the
/// schedule has no times to derive it from. A CRS called at once is one
/// visit by construction, no gap test applied at all.
/// [`rejoin_split_dwells`] then puts back together any single call an
/// unusually long dwell cut in two, which no time threshold can get right
/// on its own.
///
/// *Phase two -- map visits onto calls, in order.* The visits of the whole
/// journey are ordered by when they started and walked behind a
/// monotonically advancing `cursor` over the stop list; each is assigned to
/// the first not-yet-assigned call at or after the cursor with that CRS. A
/// repeated CRS therefore resolves by POSITION: the origin's own departure
/// lands on the origin, and the terminus arrival -- a visit that started
/// after every intermediate stop pushed the cursor down the list -- lands
/// on the terminus, even though both say only "WAT".
///
/// WHY THE TIME GAP, AND NOT THE EVENT TYPES. An earlier version of this
/// used the event types instead ("a DEPARTURE means the train has left, so
/// the next report at this CRS is the next visit"). That is sound for a
/// clean stream and wrong for a duplicated one -- and this data model
/// duplicates routinely. `trust_schema::dedup::dedup_key` hashes
/// `loc_stanox`, which the live consumer supplies and
/// `trust_event_backlog_match::replay_backlog_history` explicitly does not
/// (a named, accepted limitation in its own doc comment), so one real-world
/// event written down both paths lands as two `train_movement_events` rows
/// under two different dedup keys. A second `WAT DEPARTURE` for the origin
/// then read as "the train has departed a second time", walked forward and
/// landed on the TERMINUS -- re-creating, from a duplicate, the exact bug
/// this function exists to fix. Clustering by time is immune to that: a
/// duplicate sits at (or within seconds of) its original's timestamp, so it
/// always falls inside the same visit.
///
/// Four further deliberate details:
/// * WITHIN a visit the winner is the LAST-RECEIVED event -- the largest
///   index into `events`, which the query returns in `received_at` order.
///   That is precisely the old `DISTINCT ON ... ORDER BY received_at DESC`
///   rule, preserved exactly, and it means a corrected report still
///   supersedes the original even when the correction revises the timestamp
///   backwards. Only the GROUPING uses timestamps; the choice of winner
///   never does.
/// * Visits are ordered by their earliest event's own TRUST timestamp, not
///   by delivery order, so a late-written row can't drag the cursor past
///   stops the train hasn't reached. Both fields of `event_instant` come
///   off the same TRUST row, so the uniform feed-wide clock skew the
///   per-stop `delay_minutes` overlay documents at length cancels out of
///   any event-to-event comparison here.
/// * When no unassigned call at or after the cursor matches, the visit
///   falls back to that CRS's LAST call -- a straggling report for a stop
///   the train has already left, or more observed visits than the schedule
///   knows about (a diversion, an unscheduled reversal), folded into the
///   final scheduled call rather than dropped or allowed to overwrite an
///   earlier one. An event whose CRS appears in no stop at all still IS
///   dropped, exactly as before (design doc §3.3's "silently not merged
///   into any stop").
/// * The CRS comparison is case-insensitive on both sides, same posture as
///   every other CRS comparison in this codebase.
///
/// KNOWN RESIDUAL. If a repeated CRS's EARLIER call was never reported at
/// all and no other stop has reported either, its single visit is assigned
/// to the earlier call rather than the later one -- there is nothing in the
/// data to say the train skipped ahead. Any other reported stop resolves
/// it, because the cursor has already moved past the earlier call by then.
#[cfg(test)]
fn assign_events_to_stops(
    stops: &[JourneyStop],
    events: &[queries::MovementEventRow],
) -> Vec<Option<usize>> {
    assign_visits_to_stops(stops, events)
        .into_iter()
        .map(|visit| visit.map(|visit| visit.winner))
        .collect()
}

/// One stop's share of a train's movement events: the visit
/// [`assign_visits_to_stops`] placed on it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct StopVisit {
    /// The event the stop displays (the latest received of the visit).
    pub(crate) winner: usize,
    /// Every event of the visit, `winner` included. Indices into the
    /// events slice, whose order is received order; this list itself is
    /// not guaranteed sorted.
    pub(crate) members: Vec<usize>,
}

/// One visit while [`assign_visits_to_stops`] places it: `(start instant,
/// crs, winning event, every event)`.
type PlacedVisit<'a> = (Option<DateTime<Utc>>, &'a String, usize, Vec<usize>);

/// [`assign_events_to_stops`], keeping every event of each placed visit
/// as well as its winner (DS-180: a platform may be on the arrival when
/// the departure won).
#[expect(
    clippy::expect_used,
    reason = "the invariant is established just above; the expect message names it"
)]
pub(crate) fn assign_visits_to_stops(
    stops: &[JourneyStop],
    events: &[queries::MovementEventRow],
) -> Vec<Option<StopVisit>> {
    let mut assignment: Vec<Option<StopVisit>> = vec![None; stops.len()];
    if stops.is_empty() {
        return assignment;
    }

    // Every call at each CRS, in journey order.
    let mut calls: BTreeMap<String, Vec<usize>> = BTreeMap::new();
    for (index, stop) in stops.iter().enumerate() {
        if let Some(crs) = &stop.crs {
            calls.entry(crs.to_uppercase()).or_default().push(index);
        }
    }

    // Every event for each of those CRSes, in `received_at` order. An event
    // naming a CRS this journey never calls at is dropped here.
    let mut reports: BTreeMap<&String, Vec<usize>> = BTreeMap::new();
    for (index, event) in events.iter().enumerate() {
        if let Some((crs, _)) = calls.get_key_value(&event.loc_crs.to_uppercase()) {
            reports.entry(crs).or_default().push(index);
        }
    }

    // Phase one: `(start instant, crs, winning event, every event)` per visit.
    let mut visits: Vec<PlacedVisit<'_>> = Vec::new();
    for (crs, report_indices) in reports {
        let groups = if calls[crs].len() < 2 {
            vec![report_indices]
        } else {
            split_into_visits(events, &report_indices, revisit_gap(stops, &calls[crs]))
        };
        for group in groups {
            let Some(&winner) = group.iter().max() else {
                continue;
            };
            let started = group
                .iter()
                .filter_map(|&i| event_instant(&events[i]))
                .min();
            visits.push((started, crs, winner, group));
        }
    }

    // Phase two, in journey order: a visit that could not be placed in time
    // at all sorts LAST, never first -- `Option`'s own ordering would put
    // `None` ahead of every real instant, letting one untimed report claim a
    // call before any of the timed visits had a chance to and dragging the
    // cursor with it. Ties then break on the winning event's own received
    // order, so the walk is a total order and therefore reproducible.
    visits.sort_by(|a, b| {
        a.0.is_none()
            .cmp(&b.0.is_none())
            .then(a.0.cmp(&b.0))
            .then(a.2.cmp(&b.2))
    });
    let mut cursor = 0usize;
    for (_, crs, winner, members) in visits {
        let crs_calls = &calls[crs];
        let last_call = *crs_calls
            .last()
            .expect("a CRS key exists because a stop has it");
        let Some(target) = crs_calls
            .iter()
            .copied()
            .find(|&index| index >= cursor && assignment[index].is_none())
            // Nothing left ahead. A station called at ONCE takes the
            // straggler anyway -- overwriting its one call is exactly the
            // old "latest reported event wins" rule. A station called at
            // several times does NOT: this is a visit the schedule has no
            // call left for, and letting it overwrite the final call could
            // put another call's ARRIVAL on the terminus and have
            // `confirmed_final_arrival` read a still-running train as
            // finished. Dropping an unexplained extra report is the safer
            // of the two wrong answers.
            .or_else(|| {
                (crs_calls.len() == 1 || assignment[last_call].is_none()).then_some(last_call)
            })
        else {
            continue;
        };
        assignment[target] = Some(StopVisit { winner, members });
        cursor = cursor.max(target);
    }

    assignment
}

/// Half the shortest interval the SCHEDULE puts between two consecutive
/// calls at one station -- the widest gap between two reports that can
/// still safely be read as one visit (see `assign_events_to_stops`).
/// Derived from the CIF times on the stops themselves, which are internally
/// consistent, so this adapts to the route rather than assuming one number
/// fits a 20-minute city loop and a 6-hour cross-country diagram alike.
///
/// `MIN_REVISIT_GAP` floors it so a degenerate schedule (two calls a couple
/// of minutes apart) can't make the gap so small that an ordinary dwell
/// reads as two visits. `DEFAULT_REVISIT_GAP` covers a stop list with no
/// usable scheduled times at all -- comfortably longer than any station
/// dwell, comfortably shorter than any real interval between two calls at
/// one station.
fn revisit_gap(stops: &[JourneyStop], crs_calls: &[usize]) -> Duration {
    let scheduled = |index: usize| -> Option<DateTime<Utc>> {
        stops[index]
            .timetable
            .working_minute_arrival
            .or(stops[index].timetable.working_minute_departure)
    };
    let shortest = crs_calls
        .windows(2)
        .filter_map(|pair| match (scheduled(pair[0]), scheduled(pair[1])) {
            (Some(earlier), Some(later)) if later > earlier => Some(later - earlier),
            _ => None,
        })
        .min();
    match shortest {
        Some(gap) => (gap / 2).max(MIN_REVISIT_GAP),
        None => DEFAULT_REVISIT_GAP,
    }
}

/// Cuts one station's reports into visits wherever consecutive reports are
/// `gap` or more apart -- see `assign_events_to_stops`'s phase one.
/// `report_indices` is in `received_at` order and stays that way inside each
/// returned group, so a group's largest element is still its
/// latest-received event.
///
/// A report with no timestamp of its own can't be placed by time, so it
/// joins the LAST visit -- keeping the old "latest reported event wins"
/// behaviour for it rather than inventing a position for it. Reports that
/// are all untimed therefore form a single visit.
#[expect(
    clippy::expect_used,
    reason = "the invariant is established just above; the expect message names it"
)]
fn split_into_visits(
    events: &[queries::MovementEventRow],
    report_indices: &[usize],
    gap: Duration,
) -> Vec<Vec<usize>> {
    let mut timed: Vec<(DateTime<Utc>, usize)> = report_indices
        .iter()
        .filter_map(|&index| event_instant(&events[index]).map(|at| (at, index)))
        .collect();
    timed.sort_by_key(|&(at, index)| (at, index));

    let mut groups: Vec<Vec<usize>> = Vec::new();
    let mut previous: Option<DateTime<Utc>> = None;
    for (at, index) in timed {
        if previous.is_none_or(|earlier| at - earlier >= gap) {
            groups.push(Vec::new());
        }
        groups
            .last_mut()
            .expect("the first iteration always pushes a group")
            .push(index);
        previous = Some(at);
    }

    let untimed = report_indices
        .iter()
        .copied()
        .filter(|&index| event_instant(&events[index]).is_none());
    if groups.is_empty() {
        groups.push(Vec::new());
    }
    groups
        .last_mut()
        .expect("non-empty by the guard above")
        .extend(untimed);

    // `received_at` order within each visit -- `timed` was sorted by
    // instant, and the untimed tail was appended after it.
    for group in &mut groups {
        group.sort_unstable();
    }
    groups.retain(|group| !group.is_empty());
    rejoin_split_dwells(events, groups)
}

/// Every event in `group` is a report of type `event_type`, and there is at
/// least one. Used only by [`rejoin_split_dwells`].
fn every_report_is(
    events: &[queries::MovementEventRow],
    group: &[usize],
    event_type: &str,
) -> bool {
    !group.is_empty()
        && group
            .iter()
            .all(|&index| events[index].event_type.as_deref() == Some(event_type))
}

/// Puts back together a single call that [`split_into_visits`]'s time gap
/// cut in two, using the one thing the event types CAN say safely.
///
/// A dwell longer than `revisit_gap` is rare but real -- a train held at a
/// platform during disruption, at a station the same journey calls at again
/// later -- and splitting one call into two costs more than a cosmetic
/// error: the surplus visit consumes the next call's slot, every later
/// visit at that CRS cascades one position along, and an intermediate
/// call's ARRIVAL can end up on the terminus, where
/// [`confirmed_final_arrival`] would read it as a still-running train
/// having finished.
///
/// The asymmetry this leans on: within ONE call the order is always ARRIVAL
/// then DEPARTURE, so a group of arrivals immediately followed by a group of
/// departures is overwhelmingly likely to be one call, and is rejoined. The
/// reverse order -- departures then arrivals -- is precisely the shape of a
/// genuine revisit (a loop's origin DEPARTURE, then its terminus ARRIVAL an
/// hour later), and is never merged. Anything else (a `PASS`, which is a
/// whole call by itself, a group that already holds both types, an untyped
/// report) is left alone too.
///
/// HOW FAR THAT HOLDS. "Arrivals then departures is one call" is an
/// inference, not a certainty: it assumes each call reports both halves. Two
/// genuinely separate calls, the first having lost its DEPARTURE report and
/// the second its ARRIVAL, present the same shape and are wrongly rejoined
/// -- the earlier call then shows nothing. That needs two complementary
/// report losses at one station in one journey, and its cost is confined to
/// display: the merged visit's winner is the DEPARTURE, and
/// [`confirmed_final_arrival`] needs a winning event whose own type is
/// `ARRIVAL` (a departure winner may now carry the visit's arrival actual,
/// DS-638, but never reads as the confirmed terminus), so it cannot be made
/// to read a still-running train as finished by it. The same bound
/// applies to the mirror case, where an untimed report of a different type
/// lands in the departures group (`split_into_visits` appends untimed
/// reports to the last group) and suppresses a rejoin that should have
/// happened. Both are regression-tested below, and both fail in the safe
/// direction -- a missing arrival, never an invented one.
fn rejoin_split_dwells(
    events: &[queries::MovementEventRow],
    groups: Vec<Vec<usize>>,
) -> Vec<Vec<usize>> {
    let mut rejoined: Vec<Vec<usize>> = Vec::with_capacity(groups.len());
    for group in groups {
        if let Some(previous) = rejoined.last_mut()
            && every_report_is(events, previous, "ARRIVAL")
            && every_report_is(events, &group, "DEPARTURE")
        {
            previous.extend(group);
            previous.sort_unstable();
            continue;
        }
        rejoined.push(group);
    }
    rejoined
}

/// How many minutes past a train's estimated final-stop arrival counts as
/// "may have arrived" (`may_have_arrived`, below) -- generous enough to
/// absorb the estimate's own imprecision (a delay observed at wherever the
/// train was last actually reported is propagated forward UNIFORMLY, not
/// re-measured at each stop), while still catching a train that's
/// genuinely stopped reporting within the same rail-service-length
/// timescale the rest of this module already reasons in.
const MAY_HAVE_ARRIVED_THRESHOLD: Duration = Duration::minutes(15);

/// Sets each stop's `platform_basis` and `display_platform`, and compares
/// its live platform against the timetable's booked one for
/// `platform_changed` (DS-127, spec section 6.2). Run after every platform
/// overlay (`apply_origin_platform`, the board match).
///
/// - A confirmed platform (`platform_evidence`, DS-180) wins: it becomes
///   `platform`, on basis `confirmed`, with `platform_status` `active`
///   and `planned_platform` set to the booked platform when one is known
///   (else the board's first-seen platform stays), so `platform_changed`
///   names the platform it changed from. See
///   `platform_confirmation`'s module doc for when evidence is set.
///   The Darwin Push Port's confirmed flag (DS-152, `pushport_platform`)
///   is one more evidence source.
/// - Else a live `platform` is shown, on basis `board`.
/// - Else the `booked_platform`, on basis `booked`: provisional, nothing
///   live has shown it.
/// - `platform_changed`: against `booked_platform` when both are known
///   ([`platforms_differ`]); otherwise the first-seen comparison the board
///   overlay already made stays as it is (for a confirmed platform with
///   no booked one: against that first-seen platform).
pub fn apply_platform_basis(stops: &mut [JourneyStop]) {
    for stop in stops.iter_mut() {
        let booked = stop
            .booked_platform
            .as_deref()
            .map(str::trim)
            .filter(|p| !p.is_empty());
        if let Some(evidence) = &stop.platform_evidence {
            let confirmed = evidence.platform.clone();
            match booked {
                Some(booked) => {
                    stop.platform_changed = platforms_differ(&confirmed, booked);
                    stop.planned_platform = Some(booked.to_string());
                }
                None => {
                    stop.platform_changed = stop
                        .planned_platform
                        .as_deref()
                        .is_some_and(|first_seen| platforms_differ(&confirmed, first_seen));
                }
            }
            stop.platform = Some(confirmed.clone());
            stop.platform_status = Some(PlatformStatus::Active);
            stop.platform_basis = Some(PlatformBasis::Confirmed);
            stop.display_platform = Some(confirmed);
            continue;
        }
        if let (Some(live), Some(booked)) = (stop.platform.as_deref(), booked) {
            stop.platform_changed = platforms_differ(live, booked);
        }
        (stop.platform_basis, stop.display_platform) = match (&stop.platform, booked) {
            (Some(live), _) => (Some(PlatformBasis::Board), Some(live.clone())),
            (None, Some(booked)) => (Some(PlatformBasis::Booked), Some(booked.to_string())),
            (None, None) => (None, None),
        };
    }
}

/// Whether a live platform is a different platform from the booked one.
/// Case and spaces are ignored, and so is a sub-platform letter on one side
/// only: the timetable may book "4A" where the board shows "4" (or the
/// reverse) for the same platform, which must not read as a change.
pub fn platforms_differ(live: &str, booked: &str) -> bool {
    let norm = |p: &str| -> String {
        p.chars()
            .filter(|c| !c.is_whitespace())
            .collect::<String>()
            .to_ascii_uppercase()
    };
    let (live, booked) = (norm(live), norm(booked));
    if live == booked {
        return false;
    }
    let (short, long) = if live.len() <= booked.len() {
        (&live, &booked)
    } else {
        (&booked, &live)
    };
    let same_with_suffix = !short.is_empty()
        && long.starts_with(short.as_str())
        && short.chars().last().is_some_and(|c| c.is_ascii_digit())
        && long[short.len()..].chars().all(|c| c.is_ascii_alphabetic());
    !same_with_suffix
}

/// Whether the origin's own board row gives a time estimate (`etd` is a
/// clock time): Darwin's own forecast for this departure, which supersedes
/// a predicted late start (spec section 5, "When to show it"). "On time"
/// does not: Darwin often shows it until its own knock-on runs.
pub fn origin_board_has_time_estimate(stops: &[JourneyStop]) -> bool {
    stops
        .iter()
        .find(|stop| stop.kind == Some(schedule_query::CallingPointKind::Origin))
        .and_then(|stop| stop.board.as_ref())
        .is_some_and(|board| {
            !board.is_cancelled
                && chrono::NaiveTime::parse_from_str(&board.estimated, "%H:%M").is_ok()
        })
}

/// The stop estimates from a predicted late start (DS-127): the same
/// uniform propagation as [`apply_delay_estimates`], labelled
/// `estimate_source = "previous-working"`, and only while the origin's
/// board has no time of its own ([`origin_board_has_time_estimate`]).
/// `None` leaves every estimate unset, as an unknown delay does.
pub fn apply_predicted_start_estimates(stops: &mut [JourneyStop], late_minutes: Option<i32>) {
    let Some(late_minutes) = late_minutes else {
        return;
    };
    if origin_board_has_time_estimate(stops) {
        return;
    }
    apply_delay_estimates(stops, Some(late_minutes));
    for stop in stops.iter_mut() {
        if stop.estimated_arrival.is_some() || stop.estimated_departure.is_some() {
            stop.estimate_source = Some(ds_store::trains::predicted_start::BASIS);
        }
    }
}

/// Fills in `estimated_arrival`/`estimated_departure` for every stop that
/// has no confirmed actual time yet, by propagating the train's current
/// overall delay onto that stop's CIF-derived scheduled time -- the same
/// "extrapolate forward from the currently-known delay" idea
/// `trust-consumer`'s own (currently unused) `eta::propagate_eta` encodes,
/// applied here per-stop instead of to a single next-calling-point value.
///
/// A stop that already has a confirmed `actual_arrival`/`actual_departure`
/// (the live overlay loop above already populated it from a real reported
/// movement event) is left completely alone -- this never overwrites real
/// data with a guess, matching this whole function's established "don't
/// guess when data is incomplete" convention (see the per-stop
/// `delay_minutes` overlay's own doc comment above).
///
/// A `None` `current_delay_minutes` (the train's overall delay is itself
/// unknown) leaves every stop's estimate `None` too, rather than silently
/// assuming a delay of zero -- guessing "on time" would be worse than
/// showing nothing.
pub fn apply_delay_estimates(stops: &mut [JourneyStop], current_delay_minutes: Option<i32>) {
    let Some(delay_minutes) = current_delay_minutes else {
        return;
    };
    let delay = Duration::minutes(i64::from(delay_minutes));
    for stop in stops.iter_mut() {
        if stop.actual_arrival.is_none() {
            stop.estimated_arrival = stop.timetable.working_minute_arrival.map(|t| t + delay);
        }
        if stop.actual_departure.is_none() {
            stop.estimated_departure = stop.timetable.working_minute_departure.map(|t| t + delay);
        }
    }
}

/// The server-side replacement for the frontend's old client-only "may
/// have finished" heuristic (`state.status === 'en_route' &&
/// state.nextCallingPoint === null`, which fired almost always since
/// `nextCallingPoint` is essentially never populated in practice). `true`
/// once `now` is more than `MAY_HAVE_ARRIVED_THRESHOLD` past the journey's
/// FINAL calling point's ESTIMATED arrival (`apply_delay_estimates`,
/// above, must already have been run on `stops`) -- an inference, never
/// asserted as fact (see `TrainJourney.tsx`'s copy for this field).
///
/// `false`, not an inference, whenever the final stop's `estimated_arrival`
/// is `None` -- which covers BOTH "the train has genuinely, for real,
/// already arrived" (a confirmed `actual_arrival` means
/// `apply_delay_estimates` never set an estimate for that stop at all) AND
/// "there's no schedule/delay data to estimate from" (no scheduled time,
/// or the overall delay is unknown). Neither case has anything for this
/// heuristic to safely infer from, so it stays silent rather than
/// guessing -- same posture as `apply_delay_estimates` itself.
pub fn may_have_arrived(stops: &[JourneyStop], now: DateTime<Utc>) -> bool {
    // A predicted late start (DS-127) is not evidence the train ran: a
    // train with no TRUST report at all never "may have arrived".
    stops
        .last()
        .filter(|stop| stop.estimate_source.is_none())
        .and_then(|stop| stop.estimated_arrival)
        .is_some_and(|eta| now - eta > MAY_HAVE_ARRIVED_THRESHOLD)
}

/// Real, reported evidence that this journey has finished, anchored to the
/// train's FINAL scheduled calling point BY POSITION -- `stops.last()`, the
/// end of the ordered list `build_journey_stops` produced -- and never to a
/// CRS code, which a circular or reversing service can repeat earlier in
/// the same journey.
///
/// The condition mirrors `trust_schema::journey::apply_movement`'s own
/// confirmed-terminus rule exactly, so the two can never disagree about
/// what counts: a reported `ARRIVAL` there, not a `DEPARTURE` or a `PASS`
/// (empty stock running through the terminus's own location, a diversion),
/// and only with a real `actual_arrival` behind it. `false`, not an
/// inference, for everything else -- an unreported terminus, a journey with
/// no stops at all, or a train that has only reached an earlier stop that
/// happens to share the terminus's CRS.
pub fn confirmed_final_arrival(stops: &[JourneyStop]) -> bool {
    stops.last().is_some_and(|stop| {
        stop.actual_arrival.is_some() && stop.last_event_type.as_deref() == Some("ARRIVAL")
    })
}

/// Read-time reconciliation of the stored `train_current_state.status`
/// against what the journey timeline itself can prove -- the same "read the
/// row, then overlay a computed field" shape `blend_darwin_eta` and
/// `may_have_arrived` already have on these structs, and written back to
/// the database by neither.
///
/// WHY THIS IS NEEDED. `status` is derived ONCE, as each TRUST event is
/// ingested, by `trust_schema::journey::apply_movement` -- which can only
/// recognise a finished journey if `trains.destination_crs` is already
/// known at that moment. It very often isn't: the shared ingest path writes
/// events for every train in the feed, schedule-matched or not, and
/// `routes::train::enrich_shared_train` replays a train's retained history
/// BEFORE running the schedule match that fills `destination_crs` in. Once
/// that match lands, nothing ever re-derives the status, so a train that
/// demonstrably reached its terminus hours ago stays `'en_route'` forever
/// (observed in production on L82877/2026-09-14 and on every other
/// completed service checked alongside it). Reading completion back off the
/// timeline closes that gap without a migration, a backfill, or a second
/// writer racing the live consumer for the same column.
///
/// WHERE THIS IS (AND ISN'T) APPLIED. Both single-train read routes --
/// `routes::train::attach_journey_stops` and its `_public` sibling -- call
/// this, so `GET /Train/{trackingId}` and `GET /Train/by-uid/{uid}/{date}`
/// agree. The two LIST routes do not, and deliberately: `GET /Train/mine`
/// (`train_tracking::list_tracked_trains_for_user`) and `GET
/// /public/lines/{id}/trains` (`render::line_train_json`) both read
/// `train_current_state.status` straight out of one batched SELECT, and
/// applying this would mean building a full journey timeline per row. They
/// keep showing the stored status, exactly as they did before this
/// function existed -- a known gap, not a regression, and the right fix for
/// it is to re-derive the stored status when a schedule match first
/// supplies `trains.destination_crs`, not to fan this overlay out across
/// list endpoints.
///
/// UPGRADE ONLY, and only from `'en_route'`. `'cancelled'`,
/// `'awaiting_activation'`, an already-`'completed'` row and an absent
/// status are all returned untouched: a timeline can positively prove a
/// train DID arrive, but a missing final-stop arrival proves nothing (the
/// stop's CRS may simply never have resolved -- L82877 has eight such stops)
/// and must never be read as proof a train did NOT. So this can only ever
/// move a train from "we have not noticed it finish" to "it finished",
/// never the other way.
pub fn apply_confirmed_arrival(
    status: Option<String>,
    stops: Option<&[JourneyStop]>,
) -> Option<String> {
    if status.as_deref() != Some("en_route") {
        return status;
    }
    match stops {
        Some(stops) if confirmed_final_arrival(stops) => Some("completed".to_string()),
        _ => status,
    }
}

/// Fixtures shared with sibling modules' unit tests.
#[cfg(test)]
pub(crate) mod test_support {
    use super::*;

    /// A stop at `crs`/`tiploc` with an optional booked departure
    /// (RFC 3339) and nothing else known.
    pub(crate) fn stop(
        crs: &str,
        tiploc: &str,
        kind: schedule_query::CallingPointKind,
        departs: Option<&str>,
    ) -> JourneyStop {
        JourneyStop {
            crs: Some(crs.to_string()),
            name: None,
            location_type: None,
            parent_crs: None,
            tiploc: Some(tiploc.to_string()),
            kind: Some(kind),
            actual_arrival: None,
            actual_departure: None,
            actual_arrival_is_actual: false,
            actual_departure_is_actual: false,
            estimated_arrival: None,
            estimated_departure: None,
            estimate_source: None,
            last_event_type: None,
            variation_status: None,
            delay_minutes: None,
            delay_basis: None,
            stop_status: StopStatus::Unknown,
            skip_source: None,
            platform: None,
            planned_platform: None,
            platform_changed: false,
            platform_status: None,
            booked_platform: None,
            platform_basis: None,
            platform_suppressed: false,
            display_platform: None,
            platform_evidence: None,
            live_status: None,
            late_minutes: None,
            cancelled: false,
            board: None,
            timetable: StopTimetable {
                working_minute_arrival: None,
                working_minute_departure: departs.map(|at| at.parse().unwrap()),
                ..StopTimetable::default()
            },
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn blank_stop() -> JourneyStop {
        JourneyStop {
            crs: None,
            name: None,
            location_type: None,
            parent_crs: None,
            tiploc: None,
            kind: None,
            actual_arrival: None,
            actual_departure: None,
            actual_arrival_is_actual: false,
            actual_departure_is_actual: false,
            estimated_arrival: None,
            estimated_departure: None,
            estimate_source: None,
            last_event_type: None,
            variation_status: None,
            delay_minutes: None,
            delay_basis: None,
            stop_status: StopStatus::Unknown,
            skip_source: None,
            platform: None,
            planned_platform: None,
            platform_changed: false,
            platform_status: None,
            booked_platform: None,
            platform_basis: None,
            platform_suppressed: false,
            display_platform: None,
            platform_evidence: None,
            live_status: None,
            late_minutes: None,
            cancelled: false,
            board: None,
            timetable: StopTimetable {
                working_minute_arrival: None,
                working_minute_departure: None,
                ..StopTimetable::default()
            },
        }
    }

    /// Builds one `RawCallingPoint` the same way a real
    /// `trains.calling_points` row does: `tiploc` exactly as the CIF
    /// schedule body carried it, i.e. space-padded to 7 characters.
    fn raw_cp(tiploc: &str) -> RawCallingPoint {
        RawCallingPoint {
            tiploc: tiploc.to_string(),
            kind: schedule_query::CallingPointKind::Intermediate,
            booked_arrival: "08:00:00".parse().ok(),
            booked_departure: "08:01:00".parse().ok(),
            day_offset: 0,
            platform: None,
            timetable: RawTimetable::default(),
        }
    }

    /// A stored `trains.calling_points` blob carries public times, exact
    /// working times and direction through to the stop; an older blob
    /// without them falls back to the half-minute flags and kind-based
    /// direction. A public arrival rounded past midnight lands on the next
    /// day.
    #[test]
    fn stops_carry_public_and_working_times_and_direction() {
        let service_date: NaiveDate = "2026-10-01".parse().unwrap();
        let raw: Vec<RawCallingPoint> = serde_json::from_value(serde_json::json!([
            {
                "tiploc": "MKNSCEN", "kind": "Intermediate",
                "bookedArrival": "20:50:00", "bookedDeparture": "20:52:00",
                "isHalfMinuteArrival": true, "isHalfMinuteDeparture": true,
                "publicArrival": "20:51:00", "publicDeparture": "20:52:00",
                "workingArrival": "20:50:30", "workingDeparture": "20:52:30",
                "canBoard": false, "canAlight": true, "requestStop": true
            },
            {
                "tiploc": "WVRMPTN", "kind": "Terminate",
                "bookedArrival": "23:59:00", "isHalfMinuteArrival": true,
                "publicArrival": "00:00:00"
            },
            {
                "tiploc": "EUSTON", "kind": "Origin", "bookedDeparture": "20:16:00"
            }
        ]))
        .unwrap();
        let stops = stops_from_calling_points(&raw, &HashMap::new(), service_date);
        let at = |s: &str| Some(s.parse::<DateTime<Utc>>().unwrap());

        let milton = &stops[0].timetable;
        assert_eq!(milton.public_arrival, at("2026-10-01T19:51:00Z"));
        assert_eq!(milton.working_arrival, at("2026-10-01T19:50:30Z"));
        assert_eq!(milton.working_departure, at("2026-10-01T19:52:30Z"));
        assert!(!milton.can_board && milton.can_alight && milton.request_stop);

        let terminus = &stops[1].timetable;
        assert_eq!(
            terminus.public_arrival,
            at("2026-10-01T23:00:00Z"),
            "00:00 BST next day"
        );
        // No `workingArrival` stored: rebuilt from the half-minute flag.
        assert_eq!(terminus.working_arrival, at("2026-10-01T22:59:30Z"));
        assert!(
            !terminus.can_board && terminus.can_alight,
            "kind-based default"
        );

        let origin = &stops[2].timetable;
        assert!(origin.can_board && !origin.can_alight);
        assert_eq!(origin.public_departure, None);

        // R-043: a stop dwelling across midnight departs the next day, and
        // so do its public and working departures.
        let dwell: Vec<RawCallingPoint> = serde_json::from_value(serde_json::json!([{
            "tiploc": "BLFR", "kind": "Intermediate",
            "bookedArrival": "23:55:00", "bookedDeparture": "00:02:00",
            "publicArrival": "23:55:00", "publicDeparture": "00:02:00",
            "workingDeparture": "00:02:30"
        }]))
        .unwrap();
        let dwell = &stops_from_calling_points(&dwell, &HashMap::new(), service_date)[0];
        assert_eq!(
            dwell.timetable.working_minute_arrival,
            at("2026-10-01T22:55:00Z")
        );
        assert_eq!(
            dwell.timetable.working_minute_departure,
            at("2026-10-01T23:02:00Z")
        );
        assert_eq!(dwell.timetable.public_departure, at("2026-10-01T23:02:00Z"));
        assert_eq!(
            dwell.timetable.working_departure,
            at("2026-10-01T23:02:30Z")
        );
        assert_eq!(dwell.timetable.public_arrival, at("2026-10-01T22:55:00Z"));

        let json = serde_json::to_value(&stops[0]).unwrap();
        assert_eq!(json["publicArrival"], "2026-10-01T19:51:00Z");
        assert_eq!(json["canBoard"], false);
        assert_eq!(json["requestStop"], true);
        assert!(json.get("timetable").is_none(), "flattened onto the stop");
        assert!(json.get("workingMinuteArrival").is_none(), "internal only");
    }

    /// Design doc §9 decision 1, switched 2026-10-20: `scheduled*` serve the
    /// PUBLIC time where it differs from the working one (Milton Keynes on
    /// Avanti 9G44: WTT 20:50H, public 20:51), and the working time only on
    /// a side with no public time (the departure of a set-down-only stop, a
    /// schedule stored before public times). `working*` keep the WTT, and
    /// the internal WTT minute that TRUST and Darwin facts and estimates key
    /// on is unchanged.
    #[test]
    fn scheduled_times_are_public_and_working_times_stay_wtt() {
        let service_date: NaiveDate = "2026-10-01".parse().unwrap();
        let raw: Vec<RawCallingPoint> = serde_json::from_value(serde_json::json!([
            {
                "tiploc": "MKNSCEN", "kind": "Intermediate",
                "bookedArrival": "20:50:00", "bookedDeparture": "20:52:00",
                "isHalfMinuteArrival": true, "isHalfMinuteDeparture": true,
                "publicArrival": "20:51:00", "publicDeparture": "20:52:00",
                "workingArrival": "20:50:30", "workingDeparture": "20:52:30"
            },
            {
                "tiploc": "MOTHRWL", "kind": "Intermediate",
                "bookedArrival": "17:00:00", "bookedDeparture": "17:02:00",
                "publicArrival": "17:01:00",
                "canBoard": false, "canAlight": true
            },
            {
                "tiploc": "EUSTON", "kind": "Origin", "bookedDeparture": "20:16:00"
            }
        ]))
        .unwrap();
        let stops = stops_from_calling_points(&raw, &HashMap::new(), service_date);
        let wire = serde_json::to_value(&stops).unwrap();

        let milton = &wire[0];
        assert_eq!(milton["scheduledArrival"], "2026-10-01T19:51:00Z", "public");
        assert_eq!(milton["publicArrival"], "2026-10-01T19:51:00Z");
        assert_eq!(milton["workingArrival"], "2026-10-01T19:50:30Z", "WTT");
        assert_eq!(milton["scheduledDeparture"], "2026-10-01T19:52:00Z");
        assert_eq!(milton["workingDeparture"], "2026-10-01T19:52:30Z");
        assert_eq!(
            stops[0].timetable.working_minute_arrival,
            Some("2026-10-01T19:50:00Z".parse().unwrap()),
            "the internal WTT minute is unchanged"
        );

        // Set down only: a public arrival, no public departure.
        let motherwell = &wire[1];
        assert_eq!(motherwell["scheduledArrival"], "2026-10-01T16:01:00Z");
        assert_eq!(motherwell["publicDeparture"], serde_json::Value::Null);
        assert_eq!(
            motherwell["scheduledDeparture"], "2026-10-01T16:02:00Z",
            "no public departure: the working one"
        );

        // A schedule stored before public times: the working time.
        assert_eq!(wire[2]["scheduledDeparture"], "2026-10-01T19:16:00Z");
        assert_eq!(wire[2]["scheduledArrival"], serde_json::Value::Null);
    }

    /// Design doc §10's known gap: a pass just after midnight, stored with
    /// the evening's day offset, is dated the next day; one before midnight
    /// is left alone.
    #[test]
    fn a_pass_just_after_midnight_is_dated_the_next_day() {
        let at = |s: &str| Some(s.parse::<DateTime<Utc>>().unwrap());
        let mut stops = vec![blank_stop(), blank_stop(), blank_stop(), blank_stop()];
        stops[0].timetable.working_departure = at("2026-10-01T22:57:00Z");
        stops[1].timetable.working_pass = at("2026-10-01T22:59:00Z");
        stops[2].timetable.working_pass = at("2026-09-30T23:01:30Z");
        stops[3].timetable.working_arrival = at("2026-10-01T23:05:00Z");
        date_passes_in_order(&mut stops);
        assert_eq!(stops[1].timetable.working_pass, at("2026-10-01T22:59:00Z"));
        assert_eq!(stops[2].timetable.working_pass, at("2026-10-01T23:01:30Z"));
    }

    /// The actual regression test for the live journey-page bug (train
    /// `L82877`, 2026-09-14, SWR's Kingston loop): every calling point
    /// whose TIPLOC is shorter than the CIF schedule body's fixed
    /// 7-character field rendered as "Unknown location", because the
    /// padded stored value (`"PUTNEY "`) was looked up verbatim against
    /// `stanox_crs.tiploc`'s trimmed value (`"PUTNEY"`). The 7-character
    /// TIPLOCs on the same journey resolved fine, which is exactly why it
    /// read as "some stations are missing from the reference data" rather
    /// than as a key-format bug.
    ///
    /// The TIPLOCs, their order and their padding are taken verbatim from
    /// that journey's own live response, not invented -- the padded entries
    /// here are precisely the stops the live page showed as "Unknown
    /// location" for a reason this fix addresses.
    #[test]
    fn every_short_padded_tiploc_on_the_real_kingston_loop_journey_resolves_to_its_crs() {
        let service_date: NaiveDate = "2026-09-14".parse().unwrap();
        // Keyed as `crs_for_tiplocs_batch` returns them: normalised TIPLOCs.
        let tiploc_to_crs: HashMap<String, String> = [
            ("WATRLMN", "WAT"),
            ("ERLFLD", "EAD"),
            ("WDON", "WIM"),
            ("RAYNSPK", "RAY"),
            ("KGSTON", "KNG"),
            ("STMGTS", "SMG"),
            ("RICHMND", "RMD"),
            ("NSHEEN", "NSH"),
            ("MRTLKE", "MTL"),
            ("BARNES", "BNS"),
            ("PUTNEY", "PUT"),
        ]
        .into_iter()
        .map(|(t, c)| (t.to_string(), c.to_string()))
        .collect();

        let raw = vec![
            raw_cp("WATRLMN"), // exactly 7 -- resolved before this fix too
            raw_cp("ERLFLD "), // Earlsfield
            raw_cp("WDON   "), // Wimbledon
            raw_cp("RAYNSPK"), // exactly 7
            raw_cp("KGSTON "), // Kingston
            raw_cp("STMGTS "), // St Margarets
            raw_cp("RICHMND"), // exactly 7
            raw_cp("NSHEEN "), // North Sheen
            raw_cp("MRTLKE "), // Mortlake
            raw_cp("BARNES "), // Barnes
            raw_cp("PUTNEY "), // Putney
        ];

        let stops = stops_from_calling_points(&raw, &tiploc_to_crs, service_date);

        assert_eq!(
            stops.iter().map(|s| s.crs.as_deref()).collect::<Vec<_>>(),
            vec![
                Some("WAT"),
                Some("EAD"),
                Some("WIM"),
                Some("RAY"),
                Some("KNG"),
                Some("SMG"),
                Some("RMD"),
                Some("NSH"),
                Some("MTL"),
                Some("BNS"),
                Some("PUT"),
            ],
            "every sub-7-character TIPLOC must resolve; before this fix only the \
             exactly-7-character ones (WATRLMN, RAYNSPK, RICHMND) did"
        );
        assert!(
            stops
                .iter()
                .all(|s| s.tiploc.as_deref().is_some_and(|t| t.trim() == t)),
            "the emitted wire `tiploc` must be the bare code, never the padded field"
        );
    }

    /// Regression test for the seed-fixture wire-shape mismatch the UX
    /// accessibility/usability review's §4.2 describes
    /// (docs/superpowers/specs/2026-09-17-full-service-ux-accessibility-usability-review.md):
    /// `.devdata/seed.sql`'s `trains.calling_points` blob used
    /// `crs`/`name`/`plannedArrival`/`plannedDeparture` with full zoned UTC
    /// instants, which is not `RawCallingPoint`'s actual wire shape at all
    /// (`tiploc`/`kind`/`bookedArrival`/`bookedDeparture` as **naive
    /// London wall-clock** `NaiveTime` values, camelCase) -- so a seed row
    /// shaped like the old fixture fails `serde_json::from_value` outright
    /// (`could not build journey stops`, `crates/api/src/routes/train.rs:966`),
    /// and even a corrected shape that mistakenly treated the booked times
    /// as already-UTC would be silently an hour off for any BST service
    /// date.
    ///
    /// This is a DB-free counterpart to the `#[ignore]`d live-database test
    /// `db_tests::build_journey_stops_from_calling_points_json_resolves_tiploc_to_crs_and_kind`
    /// below, which only asserts `scheduled_departure`/`scheduled_arrival`
    /// are `Some` -- not that the UTC *value* is correct. This proves both
    /// halves: (1) the real camelCase wire shape deserializes successfully
    /// into `RawCallingPoint`, and (2) a naive `bookedDeparture`/
    /// `bookedArrival` London wall-clock value on a BST service date
    /// converts through `london_to_utc` to the correct UTC instant -- one
    /// hour earlier, not equal to the naive value reinterpreted as UTC.
    #[test]
    fn real_wire_shape_calling_points_json_deserializes_and_converts_bst_wall_clock_to_utc() {
        let service_date: NaiveDate = "2026-09-17".parse().unwrap(); // BST: UTC+1
        let calling_points_json = serde_json::json!([
            {
                "tiploc": "KNGX",
                "kind": "Origin",
                "bookedArrival": null,
                "bookedDeparture": "09:00:00",
                "dayOffset": 0
            },
            {
                "tiploc": "EDINBUR",
                "kind": "Terminate",
                "bookedArrival": "13:30:00",
                "bookedDeparture": null,
                "dayOffset": 0
            }
        ]);

        let raw: Vec<RawCallingPoint> = serde_json::from_value(calling_points_json).expect(
            "the real trains.calling_points wire shape must deserialize into RawCallingPoint",
        );

        let tiploc_to_crs: HashMap<String, String> = [
            ("KNGX".to_string(), "KGX".to_string()),
            ("EDINBUR".to_string(), "EDB".to_string()),
        ]
        .into_iter()
        .collect();

        let stops = stops_from_calling_points(&raw, &tiploc_to_crs, service_date);

        assert_eq!(stops.len(), 2);
        assert_eq!(stops[0].crs.as_deref(), Some("KGX"));
        assert_eq!(
            stops[0].timetable.working_minute_departure,
            Some("2026-09-17T08:00:00Z".parse().unwrap()),
            "09:00 London wall-clock on a BST date (UTC+1) must convert to 08:00 UTC, not be \
             reinterpreted as already-UTC 09:00 -- the exact regression a zoned-instant \
             `plannedDeparture` fixture shape would mask"
        );
        assert_eq!(stops[1].crs.as_deref(), Some("EDB"));
        assert_eq!(
            stops[1].timetable.working_minute_arrival,
            Some("2026-09-17T12:30:00Z".parse().unwrap()),
            "13:30 London wall-clock on a BST date (UTC+1) must convert to 12:30 UTC"
        );
    }

    /// Task 3.6.2's regression test for the whole TIPLOC->CRS->name chain,
    /// DB-free: chains [`stops_from_calling_points`] straight into
    /// [`apply_station_names`] for a stop whose feed data supplies only a
    /// TIPLOC (no CRS, no name -- exactly what `trains.calling_points`
    /// actually carries), proving both halves of the join actually run
    /// server-side rather than leaving a `journeyStopLabel` fallback on the
    /// frontend to do the whole job. Before this fix landed (Task 0.2's
    /// fixture correction plus the tiploc-padding fix above), a broken link
    /// anywhere in this chain surfaced on the train detail page as "Unknown
    /// location"; this test would have caught it without a live Postgres
    /// connection.
    #[test]
    fn tiploc_to_crs_to_name_resolves_end_to_end_for_a_stop_with_only_a_tiploc() {
        let service_date: NaiveDate = "2026-09-17".parse().unwrap();
        let tiploc_to_crs: HashMap<String, String> = [("KNGX".to_string(), "KGX".to_string())]
            .into_iter()
            .collect();
        let names: HashMap<String, String> =
            [("KGX".to_string(), "LONDON KINGS CROSS".to_string())]
                .into_iter()
                .collect();

        let raw = vec![raw_cp("KNGX")];
        let mut stops = stops_from_calling_points(&raw, &tiploc_to_crs, service_date);
        assert_eq!(
            stops[0].name, None,
            "name is not yet resolved by stops_from_calling_points alone"
        );

        apply_station_names(&mut stops, &names);

        assert_eq!(
            stops[0].crs.as_deref(),
            Some("KGX"),
            "the tiploc->crs half of the join"
        );
        assert_eq!(
            stops[0].name.as_deref(),
            Some("LONDON KINGS CROSS"),
            "the crs->name half of the join -- together, a stop whose only feed \
             data is a bare tiploc must end up with a real display name, not \
             fall through to the frontend's generic fallback"
        );
    }

    fn location(
        tiploc: &str,
        display: &str,
        kind: &str,
        parent: Option<&str>,
    ) -> (String, LocationInfo) {
        let kind = common::location_naming::LocationType::parse(kind).unwrap();
        let names = common::location_naming::location_name(display, kind);
        (
            tiploc.to_string(),
            LocationInfo {
                tiploc: tiploc.to_string(),
                name: names.name,
                display_name: names.display_name,
                location_type: kind,
                parent_crs: parent.map(str::to_string),
                parent_name: None,
            },
        )
    }

    /// A bus stop, a working-only signal and a station on one journey: the
    /// bus stop and signal get their `tiploc_locations` names and types, the
    /// bus stop its parent, the station keeps its own name and is typed
    /// `station`.
    #[test]
    fn locations_name_and_type_every_stop_without_a_station_name() {
        use common::location_naming::LocationType;
        let service_date: NaiveDate = "2026-10-07".parse().unwrap();
        let tiploc_to_crs: HashMap<String, String> = [("RDNGSTN".to_string(), "RDG".to_string())]
            .into_iter()
            .collect();
        let names: HashMap<String, String> = [("RDG".to_string(), "Reading".to_string())]
            .into_iter()
            .collect();
        let locations: HashMap<String, LocationInfo> = [
            location(
                "HTRBUS3",
                "HEATHROW TERMINAL 3 BUS",
                "bus_stop",
                Some("HXX"),
            ),
            location("MARY10", "MARYLEBONE 10 SIGNAL", "passing_point", None),
            location("RDNGSTN", "READING", "station", None),
        ]
        .into_iter()
        .collect();

        let raw = vec![
            raw_cp("HTRBUS3"),
            raw_cp("MARY10 "),
            raw_cp("RDNGSTN"),
            raw_cp("NOWHERE"),
        ];
        let mut stops = stops_from_calling_points(&raw, &tiploc_to_crs, service_date);
        apply_station_names(&mut stops, &names);
        apply_locations(&mut stops, &locations);

        assert_eq!(
            stops[0].name.as_deref(),
            Some("Heathrow Terminal 3 (bus stop)")
        );
        assert_eq!(stops[0].location_type, Some(LocationType::BusStop));
        assert_eq!(stops[0].parent_crs.as_deref(), Some("HXX"));
        assert_eq!(stops[0].crs, None);
        assert_eq!(stops[1].name.as_deref(), Some("Marylebone 10 Signal"));
        assert_eq!(stops[1].location_type, Some(LocationType::PassingPoint));
        assert_eq!(stops[1].parent_crs, None);
        assert_eq!(stops[2].name.as_deref(), Some("Reading"));
        assert_eq!(stops[2].location_type, Some(LocationType::Station));
        // Unknown everywhere: still unnamed, untyped.
        assert_eq!(stops[3].name, None);
        assert_eq!(stops[3].location_type, None);

        let json = serde_json::to_value(&stops[0]).unwrap();
        assert_eq!(json["locationType"], "bus_stop");
        assert_eq!(json["parentCrs"], "HXX");
    }

    /// A station CRS with no `stations` row still gets a name.
    #[test]
    fn a_station_without_a_stations_row_takes_the_location_name() {
        let service_date: NaiveDate = "2026-10-07".parse().unwrap();
        let tiploc_to_crs: HashMap<String, String> = [("WATCHET".to_string(), "WCT".to_string())]
            .into_iter()
            .collect();
        let locations: HashMap<String, LocationInfo> =
            [location("WATCHET", "WATCHET", "station", None)]
                .into_iter()
                .collect();
        let mut stops =
            stops_from_calling_points(&[raw_cp("WATCHET")], &tiploc_to_crs, service_date);
        apply_station_names(&mut stops, &HashMap::new());
        apply_locations(&mut stops, &locations);
        assert_eq!(stops[0].name.as_deref(), Some("Watchet"));
        assert_eq!(stops[0].crs.as_deref(), Some("WCT"));
    }

    /// The train detail page renders its header departure time and its
    /// timetable rows from two **independently written** values, and this
    /// test is the guard that they name the same instant.
    ///
    /// - The header (`frontend/app/train/[uid]/[date]/page.tsx`'s
    ///   `pinScheduledDeparture: train.scheduledDeparture` ->
    ///   `frontend/lib/trackingName.ts`'s `formatTime`) renders the
    ///   `trains.scheduled_departure` **column**, which
    ///   [`crate::data::trains::find_or_create_train_with_schedule_match`]
    ///   binds verbatim from the caller's `pin_scheduled_departure` -- an
    ///   already-zoned `DateTime<Utc>`, never re-converted.
    /// - The timetable row (`frontend/components/JourneyTimeline.tsx`)
    ///   used to render the working departure; the internal
    ///   `stops[i].timetable.working_minute_departure` still holds it, and
    ///   [`JourneyStop::from_calling_point`] derives it by pushing the
    ///   calling point's **naive London wall-clock** `bookedDeparture`
    ///   through [`london_to_utc`].
    ///
    /// Nothing in the type system ties those two together: a
    /// `scheduled_departure` written as a bare wall-clock time with a `Z`
    /// stapled on ("09:00:00Z" meaning 09:00 *London*) sits happily beside
    /// a `bookedDeparture` of `"09:00:00"` that this module correctly
    /// resolves to 08:00Z, and the page then shows 10:00 in its header and
    /// 09:00 in its table -- a clean one-hour disagreement for the ~7
    /// months of BST, invisible in winter. That is the class of bug this
    /// test exists to catch.
    ///
    /// In production the two cannot actually drift, and it is worth
    /// recording why, because it is a real invariant rather than a
    /// coincidence: `schedule_matching::find_schedule_match` picks the
    /// matched schedule with `schedule_query::match_pin`, which keeps a
    /// candidate only when `|pin_scheduled_departure -
    /// london_to_utc(booked_departure)| <= common::MATCH_TOLERANCE` -- the
    /// *same* conversion this module applies. `attempt_schedule_match`
    /// then writes that match's `calling_points` and the pin instant onto
    /// the `trains` row in one call, so the two columns are always written
    /// together from one agreeing match. An hour of BST error is 60
    /// minutes, far outside the 20-minute tolerance, so it would make the
    /// match fail outright (no `calling_points` at all) rather than
    /// produce a mismatched pair. A fixture or backfill that writes the
    /// two columns by hand bypasses that check entirely -- hence this
    /// test.
    #[test]
    fn origin_stops_scheduled_departure_equals_the_pin_instant_it_was_matched_against() {
        let service_date: NaiveDate = "2026-09-17".parse().unwrap(); // BST: UTC+1

        // Exactly what `trains.calling_points` holds: naive London
        // wall-clock times, camelCase, no zone.
        let raw: Vec<RawCallingPoint> = serde_json::from_value(serde_json::json!([
            {
                "tiploc": "KNGX",
                "kind": "Origin",
                "bookedArrival": null,
                "bookedDeparture": "09:00:00",
                "dayOffset": 0
            },
            {
                "tiploc": "EDINBUR",
                "kind": "Terminate",
                "bookedArrival": "13:30:00",
                "bookedDeparture": null,
                "dayOffset": 0
            }
        ]))
        .expect("the real trains.calling_points wire shape must deserialize");

        // What `trains.scheduled_departure` holds for the same train: the
        // pin instant, stored already-zoned and NEVER re-converted (see
        // `find_or_create_train_with_schedule_match`). A correctly
        // authored one names the same moment as the origin calling point's
        // 09:00 London wall clock, i.e. 08:00 UTC on a BST date.
        let pin_scheduled_departure: DateTime<Utc> = "2026-09-17T08:00:00Z".parse().unwrap();

        let stops = stops_from_calling_points(&raw, &HashMap::new(), service_date);

        assert_eq!(
            stops[0].timetable.working_minute_departure,
            Some(pin_scheduled_departure),
            "the origin stop's scheduled_departure (rendered in the timetable) and the pin \
             instant mirrored onto trains.scheduled_departure (rendered in the page header) \
             must be the same instant -- if this fails, the detail page shows two different \
             departure times for one train"
        );

        // The production invariant itself, stated as an assertion:
        // `match_pin` would only ever have produced this pairing if the
        // two were within `MATCH_TOLERANCE` of each other.
        let delta =
            (pin_scheduled_departure - stops[0].timetable.working_minute_departure.unwrap()).abs();
        assert!(
            delta <= common::MATCH_TOLERANCE,
            "schedule_query::match_pin would never have matched this pin to this schedule: \
             delta {delta} exceeds common::MATCH_TOLERANCE"
        );

        // And the specific way it goes wrong: a `scheduled_departure`
        // authored as the wall-clock time with a `Z` stapled on is an hour
        // late, which is both unequal AND outside the match tolerance --
        // i.e. unreachable through the real write path.
        let naively_zoned: DateTime<Utc> = "2026-09-17T09:00:00Z".parse().unwrap();
        assert_ne!(
            stops[0].timetable.working_minute_departure,
            Some(naively_zoned),
            "09:00 London on a BST date is 08:00Z, not 09:00Z"
        );
        assert!(
            (naively_zoned - stops[0].timetable.working_minute_departure.unwrap()).abs()
                > common::MATCH_TOLERANCE,
            "an hour of BST error must be outside MATCH_TOLERANCE -- that is why the real \
             schedule-matching path cannot produce this mismatch"
        );
    }

    #[test]
    fn both_of_vauxhalls_real_tiplocs_resolve_when_the_crosswalk_holds_both() {
        // Regression test for tiploc_key's "What this does NOT fix" item 1
        // (now closed -- see docs/superpowers/plans/2026-09-24-tiploc-crs-crosswalk-plan.md
        // and crates/schedule-reference::parser::resolve_tiploc_crs). Before
        // that fix, `tiploc_to_crs` could only ever contain ONE of
        // VAUXHLM/VAUXHLW at a time (stanox_crs's one-row-per-STANOX
        // limit) -- this test's whole point is that it now legitimately
        // contains BOTH, and both calling points on the same journey
        // resolve, exactly as they should on real train `L82877`.
        let service_date: NaiveDate = "2026-09-14".parse().unwrap();
        let tiploc_to_crs: HashMap<String, String> = [
            ("VAUXHLM".to_string(), "VXH".to_string()),
            ("VAUXHLW".to_string(), "VXH".to_string()),
        ]
        .into_iter()
        .collect();

        let stops = stops_from_calling_points(
            &[raw_cp("VAUXHLM"), raw_cp("VAUXHLW")],
            &tiploc_to_crs,
            service_date,
        );

        assert_eq!(stops[0].crs, Some("VXH".to_string()));
        assert_eq!(stops[1].crs, Some("VXH".to_string()));
    }

    #[test]
    fn both_of_clapham_junctions_real_tiplocs_resolve_when_the_crosswalk_holds_both() {
        // Same regression as `both_of_vauxhalls_real_tiplocs_resolve_when_the_crosswalk_holds_both`
        // above, for this module's OTHER real example of the same gap:
        // Clapham Junction's `CLPHMJM` (main lines) and `CLPHMJW` (Windsor
        // lines), both STANOX 87219, both real CRS `CLJ`. Before the fix,
        // `stanox_crs`'s one-row-per-STANOX limit meant `tiploc_to_crs`
        // could hold only one of these two TIPLOCs at a time; now it can
        // legitimately hold both, and both calling points resolve.
        let service_date: NaiveDate = "2026-09-14".parse().unwrap();
        let tiploc_to_crs: HashMap<String, String> = [
            ("CLPHMJM".to_string(), "CLJ".to_string()),
            ("CLPHMJW".to_string(), "CLJ".to_string()),
        ]
        .into_iter()
        .collect();

        let stops = stops_from_calling_points(
            &[raw_cp("CLPHMJM"), raw_cp("CLPHMJW")],
            &tiploc_to_crs,
            service_date,
        );

        assert_eq!(stops[0].crs, Some("CLJ".to_string()));
        assert_eq!(stops[1].crs, Some("CLJ".to_string()));
    }

    #[test]
    fn a_tiploc_with_no_crosswalk_row_still_degrades_to_none_rather_than_guessing() {
        // Unchanged behaviour, asserted so the normalization above can't
        // quietly turn a genuine miss into a fabricated match. `SHCKLGJ`
        // (Shacklegate Junction) is one of the real, correctly-unresolvable
        // non-station timing points on the same live journey -- see
        // `tiploc_key`'s own "What this does NOT fix" note.
        let service_date: NaiveDate = "2026-09-14".parse().unwrap();
        let tiploc_to_crs: HashMap<String, String> = [("PUTNEY".to_string(), "PUT".to_string())]
            .into_iter()
            .collect();

        let stops = stops_from_calling_points(&[raw_cp("SHCKLGJ")], &tiploc_to_crs, service_date);

        assert_eq!(stops.len(), 1);
        assert_eq!(stops[0].crs, None);
        assert_eq!(stops[0].tiploc.as_deref(), Some("SHCKLGJ"));
    }

    /// Regression test for the "spurious non-station rows" symptom,
    /// confirmed against live production data for train `Y80908` on
    /// 2026-09-23 (Birmingham New Street to London Euston): `HANSLPJ`
    /// (Hanslope Junction), a genuine non-station timing point with no
    /// booked public arrival or departure, resolved to CRS `XHN` --
    /// `schedule_query::parser::resolve`'s STANOX-disambiguation policy
    /// accepts an X-prefixed pseudo-CRS whenever it is the sole candidate
    /// for its STANOX (see `queries::is_bookable_crs`'s own doc comment). Before
    /// this fix that `crs` survived into the stop and
    /// `frontend/components/JourneyTimeline.tsx`'s `resolvedStopLabel`
    /// (`stop.name` -> `stop.crs` -> ...) rendered the bare pseudo-code
    /// "XHN" as if it were a real, if terse, station name. This asserts the
    /// fix: such a stop's `crs` is blanked to `None`, exactly as if the
    /// TIPLOC had never resolved at all.
    #[test]
    fn an_x_prefixed_pseudo_crs_is_blanked_rather_than_displayed_as_a_real_station() {
        let service_date: NaiveDate = "2026-09-23".parse().unwrap();
        let tiploc_to_crs: HashMap<String, String> = [("HANSLPJ".to_string(), "XHN".to_string())]
            .into_iter()
            .collect();
        let cp = RawCallingPoint {
            tiploc: "HANSLPJ".to_string(),
            kind: schedule_query::CallingPointKind::Intermediate,
            booked_arrival: None,
            booked_departure: None,
            day_offset: 0,
            platform: None,
            timetable: RawTimetable::default(),
        };

        let stops = stops_from_calling_points(&[cp], &tiploc_to_crs, service_date);

        assert_eq!(
            stops[0].crs, None,
            "an X-prefixed pseudo-CRS is not a real, displayable station identity"
        );
    }

    /// The mirror of the test directly above: a genuine, non-X-prefixed
    /// CRS (Wolverhampton, `WOL`, also on train `Y80908`'s real route)
    /// must NOT be caught by the same filter -- `queries::is_bookable_crs`
    /// only excludes the `X`-prefixed convention, never a real station code.
    #[test]
    fn a_genuine_non_x_crs_still_resolves_normally() {
        let service_date: NaiveDate = "2026-09-23".parse().unwrap();
        let tiploc_to_crs: HashMap<String, String> = [("WLVR".to_string(), "WOL".to_string())]
            .into_iter()
            .collect();

        let stops = stops_from_calling_points(&[raw_cp("WLVR")], &tiploc_to_crs, service_date);

        assert_eq!(stops[0].crs.as_deref(), Some("WOL"));
    }

    // `is_bookable_crs` itself moved to `queries` (Task: shared display-CRS
    // filter, 2026-09-24) -- its own pure-function tests moved with it, to
    // `queries::tests::is_bookable_crs_rejects_only_the_x_prefixed_convention`.
    // The two tests directly above still exercise it end-to-end through
    // `stops_from_calling_points`, this module's own real call site.

    // This module's own "looks like a station, log it at least once"
    // observability tests -- the query-time half of the fix the real
    // 2026-09-23 Northampton (`NMPTN`) production incident was closed with.
    // See `is_unresolved_booked_stop`/`log_if_unresolved_booked_stop`'s own
    // doc comments for the full reasoning.
    mod unresolved_station_logging_tests {
        use super::*;

        #[test]
        fn a_tiploc_resolved_to_a_real_bookable_crs_is_not_flagged() {
            let cp = raw_cp("OKAYSTN");
            let crs = "EUS".to_string();
            assert!(
                !is_unresolved_booked_stop(&cp, Some(&crs)),
                "a genuinely resolved station is not a gap"
            );
        }

        #[test]
        fn a_tiploc_resolved_to_an_x_prefixed_pseudo_crs_is_not_flagged() {
            // Junctions/timing points like HANSLPJ (Hanslope Junction,
            // resolved to XHN) are the legitimate-non-station case:
            // resolved_crs is Some here (the X-filter happens later, in
            // stops_from_calling_points, via queries::is_bookable_crs), so this must
            // NOT be flagged -- flagging it would defeat the whole point of
            // logging only genuine gaps.
            let cp = raw_cp("PSEUDOJ");
            let crs = "XHN".to_string();
            assert!(!is_unresolved_booked_stop(&cp, Some(&crs)));
        }

        #[test]
        fn a_tiploc_with_no_crs_row_at_all_and_a_booked_time_is_flagged() {
            let cp = raw_cp("GAPTEST"); // has both booked_arrival and booked_departure
            assert!(is_unresolved_booked_stop(&cp, None));
        }

        #[test]
        fn a_tiploc_with_no_crs_row_and_no_booked_time_at_all_is_not_flagged() {
            // A bare pass-through location (neither field set) is not a
            // genuine timed stop, even though it also has no stanox_crs
            // row -- must not be mistaken for a "looks like a station" gap.
            let cp = RawCallingPoint {
                tiploc: "PUREPASS".to_string(),
                kind: schedule_query::CallingPointKind::Intermediate,
                booked_arrival: None,
                booked_departure: None,
                day_offset: 0,
                platform: None,
                timetable: RawTimetable::default(),
            };
            assert!(!is_unresolved_booked_stop(&cp, None));
        }

        #[test]
        fn a_bookable_crs_fixture_never_marks_its_tiploc_as_logged() {
            // A fixture with a TIPLOC that resolves to a bookable CRS: no
            // log expected, proven through the REAL stops_from_calling_points
            // call path (not just the pure predicate above) by checking that
            // this dedicated, never-elsewhere-used TIPLOC is still
            // "unseen" by the shared process-lifetime dedup set afterwards.
            let service_date: NaiveDate = "2026-09-23".parse().unwrap();
            let tiploc_to_crs: HashMap<String, String> =
                [("OKAYSTN2".to_string(), "EUS".to_string())]
                    .into_iter()
                    .collect();

            let stops =
                stops_from_calling_points(&[raw_cp("OKAYSTN2")], &tiploc_to_crs, service_date);
            assert_eq!(stops[0].crs.as_deref(), Some("EUS"));
            assert!(
                UNRESOLVED_STATION_TIPLOC_LOG.should_log("OKAYSTN2"),
                "a resolved, bookable station must never be marked as a logged gap"
            );
        }

        #[test]
        fn an_x_prefixed_pseudo_crs_fixture_never_marks_its_tiploc_as_logged() {
            // A fixture with a TIPLOC that resolves to an X-prefixed
            // pseudo-CRS: no log expected -- a legitimate non-station.
            let service_date: NaiveDate = "2026-09-23".parse().unwrap();
            let tiploc_to_crs: HashMap<String, String> =
                [("PSEUDOJ2".to_string(), "XOZ".to_string())]
                    .into_iter()
                    .collect();

            let stops =
                stops_from_calling_points(&[raw_cp("PSEUDOJ2")], &tiploc_to_crs, service_date);
            assert_eq!(
                stops[0].crs, None,
                "an X-prefixed pseudo-CRS is still blanked, as queries::is_bookable_crs already covers"
            );
            assert!(
                UNRESOLVED_STATION_TIPLOC_LOG.should_log("PSEUDOJ2"),
                "a legitimate non-station (X-prefixed) must never be marked as a logged gap"
            );
        }

        #[test]
        fn an_unresolved_booked_tiploc_is_logged_exactly_once_across_repeated_calls() {
            // A fixture with a TIPLOC that fails to resolve at all: log
            // expected, exactly once even across repeated calls with the
            // same TIPLOC -- proven through the REAL stops_from_calling_points
            // call path, twice, using a TIPLOC dedicated to this one test
            // (never used elsewhere in this file) so no other test's own
            // logging can pollute this assertion.
            let service_date: NaiveDate = "2026-09-23".parse().unwrap();
            let tiploc_to_crs: HashMap<String, String> = HashMap::new(); // GAPTEST2 never resolves
            let cp = raw_cp("GAPTEST2");

            let first =
                stops_from_calling_points(std::slice::from_ref(&cp), &tiploc_to_crs, service_date);
            assert_eq!(first[0].crs, None);
            assert!(
                !UNRESOLVED_STATION_TIPLOC_LOG.should_log("GAPTEST2"),
                "the first call must already have marked this never-before-seen unresolved, \
                 booked TIPLOC as logged"
            );

            // A second call with the exact same TIPLOC must not log again --
            // still marked seen, proving the dedup holds across repeated
            // calls, not just within one.
            let second = stops_from_calling_points(&[cp], &tiploc_to_crs, service_date);
            assert_eq!(second[0].crs, None);
            assert!(
                !UNRESOLVED_STATION_TIPLOC_LOG.should_log("GAPTEST2"),
                "still marked seen after a second occurrence -- dedup, not a one-shot flag"
            );
        }
    }

    /// Real evidence for the `raw_calling_point_from_full_row` conversion
    /// (the 2026-09-23 fallback-source fix): a `schedule_calling_points_full`
    /// row shaped exactly like the real Northampton (`NMPTN`) calling point
    /// on train `Y80908` -- a genuine, booked `Intermediate` stop, unlike
    /// this file's junction fixtures above -- converts to the same
    /// `RawCallingPoint` shape the primary `trains.calling_points_json`
    /// path already produces, so both sources resolve through the exact
    /// same TIPLOC->CRS->name pipeline from there on.
    #[test]
    fn raw_calling_point_from_full_row_converts_a_real_booked_intermediate_stop() {
        let row = queries::ScheduleCallingPointFullRowForTrain {
            tiploc: "NMPTN".to_string(),
            kind: "intermediate".to_string(),
            booked_arrival: "17:08:00".parse().ok(),
            booked_departure: "17:18:00".parse().ok(),
            day_offset: 0,
            platform: None,
            ..Default::default()
        };

        let cp = raw_calling_point_from_full_row(&row).expect("a valid kind converts");

        assert_eq!(cp.tiploc, "NMPTN");
        assert_eq!(cp.kind, schedule_query::CallingPointKind::Intermediate);
        assert_eq!(cp.booked_arrival, "17:08:00".parse().ok());
        assert_eq!(cp.booked_departure, "17:18:00".parse().ok());
        assert_eq!(cp.day_offset, 0);
    }

    #[test]
    fn raw_calling_point_from_full_row_parses_origin_and_terminate_kinds() {
        let origin = queries::ScheduleCallingPointFullRowForTrain {
            tiploc: "BHAMNWS".to_string(),
            kind: "origin".to_string(),
            booked_arrival: None,
            booked_departure: "16:06:00".parse().ok(),
            day_offset: 0,
            platform: None,
            ..Default::default()
        };
        let terminate = queries::ScheduleCallingPointFullRowForTrain {
            tiploc: "EUSTON".to_string(),
            kind: "terminate".to_string(),
            booked_arrival: "18:18:00".parse().ok(),
            booked_departure: None,
            day_offset: 0,
            platform: None,
            ..Default::default()
        };

        assert_eq!(
            raw_calling_point_from_full_row(&origin)
                .expect("origin converts")
                .kind,
            schedule_query::CallingPointKind::Origin
        );
        assert_eq!(
            raw_calling_point_from_full_row(&terminate)
                .expect("terminate converts")
                .kind,
            schedule_query::CallingPointKind::Terminate
        );
    }

    /// Defensive: this table's own `CHECK (kind IN (...))` constraint
    /// should make this unreachable on real data, but the conversion still
    /// must not panic on an unexpected value -- same "tolerate an
    /// unexpected shape rather than panic" posture as every other pass in
    /// this module.
    #[test]
    fn raw_calling_point_from_full_row_returns_none_for_an_unrecognised_kind() {
        let row = queries::ScheduleCallingPointFullRowForTrain {
            tiploc: "TEST".to_string(),
            kind: "bogus".to_string(),
            booked_arrival: None,
            booked_departure: None,
            day_offset: 0,
            platform: None,
            ..Default::default()
        };

        assert!(raw_calling_point_from_full_row(&row).is_none());
    }

    fn platform_stop(
        live: Option<&str>,
        booked: Option<&str>,
        first_seen: Option<&str>,
    ) -> JourneyStop {
        JourneyStop {
            platform: live.map(str::to_string),
            planned_platform: first_seen.map(str::to_string),
            platform_changed: live.is_some() && first_seen.is_some() && live != first_seen,
            booked_platform: booked.map(str::to_string),
            ..blank_stop()
        }
    }

    #[test]
    fn a_booked_platform_alone_is_shown_as_provisional() {
        let mut stops = vec![platform_stop(None, Some("4"), None)];
        apply_platform_basis(&mut stops);
        assert_eq!(stops[0].platform_basis, Some(PlatformBasis::Booked));
        assert_eq!(stops[0].display_platform.as_deref(), Some("4"));
        assert_eq!(stops[0].platform, None);
        assert!(!stops[0].platform_changed);
        let json = serde_json::to_value(&stops[0]).unwrap();
        assert_eq!(json["platformBasis"], "booked");
        assert_eq!(json["displayPlatform"], "4");
        assert_eq!(json["estimateSource"], serde_json::Value::Null);
    }

    #[test]
    fn a_live_platform_is_compared_against_the_booked_one() {
        // The poller first saw 9 (a change made before it looked): the
        // first-seen comparison misses it, the booked one does not.
        let mut stops = vec![platform_stop(Some("9"), Some("6"), Some("9"))];
        apply_platform_basis(&mut stops);
        assert!(stops[0].platform_changed);
        assert_eq!(stops[0].platform_basis, Some(PlatformBasis::Board));
        assert_eq!(stops[0].display_platform.as_deref(), Some("9"));

        // The same platform as booked is no change, whatever was seen first.
        let mut same = vec![platform_stop(Some("6"), Some("6"), Some("5"))];
        apply_platform_basis(&mut same);
        assert!(!same[0].platform_changed);
    }

    #[test]
    fn without_a_booked_platform_the_first_seen_comparison_stays() {
        let mut stops = vec![platform_stop(Some("9"), None, Some("6"))];
        apply_platform_basis(&mut stops);
        assert!(stops[0].platform_changed);
        let mut none = vec![platform_stop(None, None, None)];
        apply_platform_basis(&mut none);
        assert_eq!(none[0].platform_basis, None);
        assert_eq!(none[0].display_platform, None);
    }

    fn platform_event(
        crs: &str,
        event_type: &str,
        at: &str,
        platform: Option<&str>,
    ) -> queries::MovementEventRow {
        queries::MovementEventRow {
            platform: platform.map(str::to_string),
            ..event(crs, event_type, at)
        }
    }

    /// DS-180, hand-written after the W33284 2026-10-25 case: booked
    /// platform 3 at Milton Keynes Central, the train's own automatic
    /// arrival there reported platform 5. Expected: confirmed, changed 3
    /// to 5, `plannedPlatform` naming the booked 3. Stops it has called at
    /// with a platform matching the booked one are confirmed unchanged;
    /// stops still to come keep their booked basis.
    #[test]
    fn a_reported_arrival_platform_confirms_and_changes_the_booked_one() {
        use schedule_query::CallingPointKind::{Intermediate, Origin, Terminate};
        let booked = |crs: &str, kind, platform: &str| JourneyStop {
            booked_platform: Some(platform.to_string()),
            ..stop_at(crs, kind)
        };
        let mut stops = vec![
            booked("EUS", Origin, "5"),
            booked("WFJ", Intermediate, "8"),
            booked("MKC", Intermediate, "3"),
            booked("NMP", Intermediate, "2"),
            booked("WVH", Terminate, "1"),
        ];
        let events = vec![
            platform_event("EUS", "DEPARTURE", "2099-10-25T23:24:00Z", Some("5")),
            platform_event("WFJ", "ARRIVAL", "2099-10-25T23:41:00Z", Some("8")),
            platform_event("WFJ", "DEPARTURE", "2099-10-25T23:42:00Z", None),
            platform_event("MKC", "ARRIVAL", "2099-10-26T00:11:00Z", Some("5")),
            platform_event("MKC", "DEPARTURE", "2099-10-26T00:15:00Z", Some("5")),
        ];
        overlay_movement_events(&mut stops, &events);
        apply_platform_basis(&mut stops);

        let mkc = &stops[2];
        assert_eq!(mkc.platform.as_deref(), Some("5"));
        assert_eq!(mkc.display_platform.as_deref(), Some("5"));
        assert_eq!(mkc.platform_basis, Some(PlatformBasis::Confirmed));
        assert!(mkc.platform_changed);
        assert_eq!(mkc.planned_platform.as_deref(), Some("3"));
        assert_eq!(mkc.booked_platform.as_deref(), Some("3"));
        assert_eq!(mkc.platform_status, Some(PlatformStatus::Active));
        let json = serde_json::to_value(mkc).unwrap();
        assert_eq!(json["platformBasis"], "confirmed");
        assert_eq!(json["platformChanged"], true);
        assert_eq!(json["plannedPlatform"], "3");
        assert_eq!(json["platform"], "5");
        assert!(json.get("platformEvidence").is_none(), "internal only");

        for (index, platform) in [(0, "5"), (1, "8")] {
            assert_eq!(stops[index].platform_basis, Some(PlatformBasis::Confirmed));
            assert_eq!(stops[index].platform.as_deref(), Some(platform));
            assert!(!stops[index].platform_changed, "stop {index}");
        }
        for index in [3, 4] {
            assert_eq!(stops[index].platform_basis, Some(PlatformBasis::Booked));
            assert_eq!(stops[index].platform, None);
        }
    }

    /// A confirmed platform overrides a disagreeing live board, and with
    /// no booked platform is compared against the board's first-seen one.
    #[test]
    fn a_confirmed_platform_beats_the_board() {
        let mut stops = vec![JourneyStop {
            platform_evidence: Some(ds_store::trains::types::PlatformEvidence {
                platform: "7".to_string(),
                source: ds_store::trains::types::PlatformEvidenceSource::TrainReport,
            }),
            ..platform_stop(Some("6"), None, Some("6"))
        }];
        apply_platform_basis(&mut stops);
        assert_eq!(stops[0].platform.as_deref(), Some("7"));
        assert_eq!(stops[0].platform_basis, Some(PlatformBasis::Confirmed));
        assert!(stops[0].platform_changed);
        assert_eq!(stops[0].planned_platform.as_deref(), Some("6"));

        let mut unchanged = vec![JourneyStop {
            platform_evidence: Some(ds_store::trains::types::PlatformEvidence {
                platform: "4".to_string(),
                source: ds_store::trains::types::PlatformEvidenceSource::TrainReport,
            }),
            ..platform_stop(None, Some("4A"), None)
        }];
        apply_platform_basis(&mut unchanged);
        assert!(
            !unchanged[0].platform_changed,
            "4 against 4A is the same platform"
        );
        assert_eq!(unchanged[0].planned_platform.as_deref(), Some("4A"));
    }

    #[test]
    fn a_sub_platform_letter_on_one_side_is_not_a_change() {
        assert!(!platforms_differ("4", "4A"));
        assert!(!platforms_differ("4a", "4"));
        assert!(!platforms_differ(" 4 ", "4"));
        assert!(platforms_differ("4", "5"));
        assert!(platforms_differ("14", "4"));
        assert!(platforms_differ("4A", "4B"));
        assert!(platforms_differ("A", "AB"));
    }

    fn timed_stop(kind: schedule_query::CallingPointKind, at: &str) -> JourneyStop {
        JourneyStop {
            kind: Some(kind),
            timetable: StopTimetable {
                working_minute_arrival: Some(at.parse().unwrap()),
                working_minute_departure: Some(at.parse().unwrap()),
                ..StopTimetable::default()
            },
            ..blank_stop()
        }
    }

    fn board(estimated: &str) -> crate::data::stop_board::StopBoard {
        crate::data::stop_board::StopBoard {
            delay_reason: None,
            cancel_reason: None,
            is_cancelled: false,
            delay_minutes: None,
            estimated: estimated.to_string(),
            observed_at: "2026-09-09T09:58:00Z".parse().unwrap(),
        }
    }

    #[test]
    fn a_predicted_late_start_fills_labelled_estimates_until_the_board_has_a_time() {
        let mut stops = vec![
            timed_stop(
                schedule_query::CallingPointKind::Origin,
                "2026-09-09T10:00:00Z",
            ),
            timed_stop(
                schedule_query::CallingPointKind::Terminate,
                "2026-09-09T10:30:00Z",
            ),
        ];
        apply_predicted_start_estimates(&mut stops, Some(7));
        assert_eq!(
            stops[1].estimated_arrival,
            Some("2026-09-09T10:37:00Z".parse().unwrap())
        );
        assert_eq!(stops[1].estimate_source, Some("previous-working"));
        // Never read as "may have arrived": no TRUST report backs it.
        assert!(!may_have_arrived(
            &stops,
            "2026-09-09T12:00:00Z".parse().unwrap()
        ));

        // "On time" on the origin board does not cancel the prediction ...
        let mut on_time = stops.clone();
        on_time[0].board = Some(board("On time"));
        for stop in &mut on_time {
            stop.estimated_arrival = None;
            stop.estimated_departure = None;
            stop.estimate_source = None;
        }
        apply_predicted_start_estimates(&mut on_time, Some(7));
        assert_eq!(on_time[1].estimate_source, Some("previous-working"));

        // ... but a time of Darwin's own does.
        let mut timed = on_time.clone();
        timed[0].board = Some(board("10:09"));
        for stop in &mut timed {
            stop.estimated_arrival = None;
            stop.estimated_departure = None;
            stop.estimate_source = None;
        }
        assert!(origin_board_has_time_estimate(&timed));
        apply_predicted_start_estimates(&mut timed, Some(7));
        assert_eq!(timed[1].estimated_arrival, None);
        assert_eq!(timed[1].estimate_source, None);

        // No prediction: nothing.
        let mut none = vec![timed_stop(
            schedule_query::CallingPointKind::Origin,
            "2026-09-09T10:00:00Z",
        )];
        apply_predicted_start_estimates(&mut none, None);
        assert_eq!(none[0].estimated_departure, None);
    }

    #[test]
    fn apply_delay_estimates_propagates_the_current_delay_onto_an_unreported_stop() {
        let mut stops = vec![JourneyStop {
            timetable: StopTimetable {
                working_minute_arrival: Some("2026-09-09T10:00:00Z".parse().unwrap()),
                working_minute_departure: Some("2026-09-09T10:02:00Z".parse().unwrap()),
                ..StopTimetable::default()
            },
            ..blank_stop()
        }];

        apply_delay_estimates(&mut stops, Some(5));

        assert_eq!(
            stops[0].estimated_arrival,
            Some("2026-09-09T10:05:00Z".parse().unwrap())
        );
        assert_eq!(
            stops[0].estimated_departure,
            Some("2026-09-09T10:07:00Z".parse().unwrap())
        );
    }

    #[test]
    fn apply_delay_estimates_never_overwrites_a_stop_with_a_confirmed_actual_time() {
        let mut stops = vec![JourneyStop {
            timetable: StopTimetable {
                working_minute_arrival: Some("2026-09-09T10:00:00Z".parse().unwrap()),
                working_minute_departure: Some("2026-09-09T10:02:00Z".parse().unwrap()),
                ..StopTimetable::default()
            },
            actual_arrival: Some("2026-09-09T10:03:00Z".parse().unwrap()),
            actual_departure: Some("2026-09-09T10:04:00Z".parse().unwrap()),
            ..blank_stop()
        }];

        apply_delay_estimates(&mut stops, Some(5));

        assert_eq!(
            stops[0].estimated_arrival, None,
            "a confirmed actual_arrival must never get an estimate alongside it"
        );
        assert_eq!(
            stops[0].estimated_departure, None,
            "a confirmed actual_departure must never get an estimate alongside it"
        );
    }

    #[test]
    fn apply_delay_estimates_estimates_arrival_and_departure_independently() {
        // A stop that's been departed from (actual_departure known) but
        // whose arrival was never reported (a PASS-only upstream gap, or
        // simply missing data) still gets an arrival estimate -- the two
        // fields are gated independently, not as a pair.
        let mut stops = vec![JourneyStop {
            timetable: StopTimetable {
                working_minute_arrival: Some("2026-09-09T10:00:00Z".parse().unwrap()),
                working_minute_departure: Some("2026-09-09T10:02:00Z".parse().unwrap()),
                ..StopTimetable::default()
            },
            actual_departure: Some("2026-09-09T10:02:00Z".parse().unwrap()),
            ..blank_stop()
        }];

        apply_delay_estimates(&mut stops, Some(3));

        assert_eq!(
            stops[0].estimated_arrival,
            Some("2026-09-09T10:03:00Z".parse().unwrap())
        );
        assert_eq!(
            stops[0].estimated_departure, None,
            "actual_departure is already confirmed"
        );
    }

    #[test]
    fn apply_delay_estimates_leaves_every_estimate_none_when_the_current_delay_is_unknown() {
        let mut stops = vec![JourneyStop {
            timetable: StopTimetable {
                working_minute_arrival: Some("2026-09-09T10:00:00Z".parse().unwrap()),
                working_minute_departure: Some("2026-09-09T10:02:00Z".parse().unwrap()),
                ..StopTimetable::default()
            },
            ..blank_stop()
        }];

        apply_delay_estimates(&mut stops, None);

        assert_eq!(stops[0].estimated_arrival, None);
        assert_eq!(stops[0].estimated_departure, None);
    }

    #[test]
    fn apply_delay_estimates_leaves_a_stop_with_no_scheduled_time_alone() {
        let mut stops = vec![blank_stop()];

        apply_delay_estimates(&mut stops, Some(10));

        assert_eq!(stops[0].estimated_arrival, None);
        assert_eq!(stops[0].estimated_departure, None);
    }

    #[test]
    fn may_have_arrived_is_false_within_the_threshold_of_the_final_stops_estimated_arrival() {
        let stops = vec![JourneyStop {
            estimated_arrival: Some("2026-09-09T10:00:00Z".parse().unwrap()),
            ..blank_stop()
        }];
        let now: DateTime<Utc> = "2026-09-09T10:10:00Z".parse().unwrap(); // 10m past
        assert!(!may_have_arrived(&stops, now));
    }

    #[test]
    fn may_have_arrived_is_true_more_than_the_threshold_past_the_final_stops_estimated_arrival() {
        let stops = vec![JourneyStop {
            estimated_arrival: Some("2026-09-09T10:00:00Z".parse().unwrap()),
            ..blank_stop()
        }];
        let now: DateTime<Utc> = "2026-09-09T10:20:00Z".parse().unwrap(); // 20m past
        assert!(may_have_arrived(&stops, now));
    }

    #[test]
    fn may_have_arrived_is_false_when_the_final_stop_has_no_estimate_at_all() {
        // Covers both a genuinely-already-arrived stop (a confirmed
        // actual_arrival means apply_delay_estimates never set an estimate)
        // and a stop with no schedule/delay data to estimate from.
        let stops = vec![blank_stop()];
        let now: DateTime<Utc> = "2026-09-09T10:20:00Z".parse().unwrap();
        assert!(!may_have_arrived(&stops, now));
    }

    #[test]
    fn may_have_arrived_is_false_for_an_empty_stop_list() {
        let now: DateTime<Utc> = "2026-09-09T10:20:00Z".parse().unwrap();
        assert!(!may_have_arrived(&[], now));
    }

    // --- Per-visit event assignment (`assign_events_to_stops`) ---

    fn stop_at(crs: &str, kind: schedule_query::CallingPointKind) -> JourneyStop {
        JourneyStop {
            crs: Some(crs.to_string()),
            kind: Some(kind),
            ..blank_stop()
        }
    }

    fn event(crs: &str, event_type: &str, at: &str) -> queries::MovementEventRow {
        queries::MovementEventRow {
            loc_crs: crs.to_string(),
            event_type: Some(event_type.to_string()),
            planned_timestamp: Some(at.parse().unwrap()),
            actual_timestamp: Some(at.parse().unwrap()),
            variation_status: Some("ON TIME".to_string()),
            gbtt_timestamp: None,
            platform: None,
        }
    }

    /// The real production shape this fix exists for, trimmed to its
    /// load-bearing stops: South Western Railway's Kingston Loop (train
    /// L82877, 2026-09-14), which departs London Waterloo and terminates
    /// back at London Waterloo, calling at Clapham Junction twice on the
    /// way round. `WAT` is the FIRST and the LAST calling point; `CLJ`
    /// appears twice in the middle without the journey ending there.
    fn kingston_loop_stops() -> Vec<JourneyStop> {
        use schedule_query::CallingPointKind::{Intermediate, Origin, Terminate};
        vec![
            stop_at("WAT", Origin),       // 0 -- 07:27 departure
            stop_at("CLJ", Intermediate), // 1 -- 07:36, outbound via Wimbledon
            stop_at("KNG", Intermediate), // 2 -- 07:58, the far side of the loop
            stop_at("RMD", Intermediate), // 3 -- 08:19, coming back via Richmond
            stop_at("CLJ", Intermediate), // 4 -- 08:35, the SECOND call here
            stop_at("WAT", Terminate),    // 5 -- 08:46 arrival, same CRS as stop 0
        ]
    }

    /// THE HEADLINE BUG. Before this fix the overlay keyed events by CRS,
    /// so the terminus's 08:49 ARRIVAL was copied onto the ORIGIN row too
    /// (and the origin's own 07:28 departure was thrown away) -- exactly
    /// what production served for L82877/2026-09-14. Each `WAT` call must
    /// now get its OWN event, resolved by position in the journey.
    #[test]
    fn assign_events_to_stops_gives_a_same_origin_terminus_loop_one_event_per_visit() {
        let stops = kingston_loop_stops();
        let events = vec![
            event("WAT", "DEPARTURE", "2026-09-14T06:28:00Z"),
            event("CLJ", "DEPARTURE", "2026-09-14T06:37:00Z"),
            event("KNG", "DEPARTURE", "2026-09-14T06:59:00Z"),
            event("RMD", "DEPARTURE", "2026-09-14T07:20:00Z"),
            event("CLJ", "DEPARTURE", "2026-09-14T07:36:00Z"),
            event("WAT", "ARRIVAL", "2026-09-14T07:49:00Z"),
        ];

        let assignment = assign_events_to_stops(&stops, &events);

        assert_eq!(
            assignment,
            vec![Some(0), Some(1), Some(2), Some(3), Some(4), Some(5)],
            "each of the six reports belongs to exactly one of the six calls, in order"
        );
    }

    /// M11 sibling (2026-10-01): a stop's `delay_minutes` goes through the
    /// same plausibility guard as every other TRUST delay. A corrupt
    /// `actual_timestamp` days away from its planned time used to show as a
    /// delay of thousands of minutes (and an `as i32` could wrap).
    #[test]
    fn overlay_movement_events_drops_an_implausible_per_stop_delay() {
        let mut stops = kingston_loop_stops();
        let mut corrupt = event("KNG", "DEPARTURE", "2026-09-14T06:58:00Z");
        corrupt.actual_timestamp = Some("2026-09-20T06:58:00Z".parse().unwrap());
        let mut late = event("CLJ", "ARRIVAL", "2026-09-14T06:36:00Z");
        late.actual_timestamp = Some("2026-09-14T06:41:00Z".parse().unwrap());

        overlay_movement_events(&mut stops, &[late, corrupt]);

        assert_eq!(stops[2].last_event_type.as_deref(), Some("DEPARTURE"));
        assert_eq!(
            stops[2].delay_minutes, None,
            "six days late is a corrupt timestamp"
        );
        assert_eq!(stops[1].delay_minutes, Some(5));
    }

    /// The same loop, read end to end: the ORIGIN must show a departure and
    /// NO arrival, and the TERMINUS the arrival -- the two facts the
    /// CRS-keyed overlay swapped.
    #[test]
    fn build_journey_overlay_puts_a_loops_arrival_on_the_terminus_not_the_origin() {
        let mut stops = kingston_loop_stops();
        let events = vec![
            event("WAT", "DEPARTURE", "2026-09-14T06:28:00Z"),
            event("WAT", "ARRIVAL", "2026-09-14T07:49:00Z"),
        ];

        overlay_movement_events(&mut stops, &events);

        assert_eq!(
            stops[0].actual_departure,
            Some("2026-09-14T06:28:00Z".parse().unwrap())
        );
        assert_eq!(
            stops[0].actual_arrival, None,
            "the origin never 'arrived' -- that report belongs to the terminus"
        );
        assert_eq!(
            stops[5].actual_arrival,
            Some("2026-09-14T07:49:00Z".parse().unwrap())
        );
        assert_eq!(stops[5].actual_departure, None);
    }

    /// THE FIX THIS EXISTS FOR. A PASS at a genuine booked calling point
    /// (`Intermediate`, with both a scheduled arrival AND departure) must
    /// NOT populate `actual_arrival`/`actual_departure` -- doing so used to
    /// make a train that ran straight through a station render identically
    /// to one that actually stopped there (`frontend/components/
    /// JourneyTimeline.tsx`'s `JourneyStopRow`: `reached = actual !== null`).
    /// `last_event_type` must still record `"PASS"` -- that signal is not
    /// lost, just no longer laundered into the `actual*` fields -- and
    /// `scheduled_arrival`/`scheduled_departure` are untouched (both were
    /// already `Some`, from the real timetable, so the `.or(...)` fallback
    /// is a no-op here anyway).
    #[test]
    fn overlay_movement_events_does_not_set_actual_times_for_a_pass_at_a_booked_stop() {
        use schedule_query::CallingPointKind::Intermediate;
        let mut stops = vec![JourneyStop {
            timetable: StopTimetable {
                working_minute_arrival: Some("2026-09-14T09:10:00Z".parse().unwrap()),
                working_minute_departure: Some("2026-09-14T09:11:00Z".parse().unwrap()),
                ..StopTimetable::default()
            },
            ..stop_at("SLO", Intermediate)
        }];
        let events = vec![event("SLO", "PASS", "2026-09-14T09:12:00Z")];

        overlay_movement_events(&mut stops, &events);

        assert_eq!(
            stops[0].actual_arrival, None,
            "a PASS at a booked stop must not read as a completed arrival"
        );
        assert_eq!(
            stops[0].actual_departure, None,
            "a PASS at a booked stop must not read as a completed departure"
        );
        assert_eq!(
            stops[0].last_event_type.as_deref(),
            Some("PASS"),
            "the PASS itself must still be recorded, for a follow-up 'Skipped' UI to key off"
        );
        assert_eq!(
            stops[0].timetable.working_minute_arrival,
            Some("2026-09-14T09:10:00Z".parse().unwrap()),
            "the real timetabled time is untouched"
        );
        assert_eq!(
            stops[0].timetable.working_minute_departure,
            Some("2026-09-14T09:11:00Z".parse().unwrap())
        );
    }

    /// The scoping half of the fix above: a PASS at a stop that is NOT a
    /// genuine two-sided booked call -- here, `Intermediate` but missing a
    /// scheduled arrival, the CIF shape of a timing point with blank public
    /// times (`schedule_query::parse::parse_calling_point`), never a real
    /// public calling point -- keeps the old behavior. There is no "booked
    /// but skipped" stop being misrepresented here, so nothing to fix.
    #[test]
    fn overlay_movement_events_still_sets_actual_times_for_a_pass_at_a_non_booked_point() {
        use schedule_query::CallingPointKind::Intermediate;
        let mut stops = vec![JourneyStop {
            ..stop_at("SLO", Intermediate)
        }];
        let events = vec![event("SLO", "PASS", "2026-09-14T09:12:00Z")];

        overlay_movement_events(&mut stops, &events);

        let expected: Option<DateTime<Utc>> = "2026-09-14T09:12:00Z".parse().ok();
        assert_eq!(stops[0].actual_arrival, expected);
        assert_eq!(stops[0].actual_departure, expected);
        assert_eq!(stops[0].last_event_type.as_deref(), Some("PASS"));
    }

    /// Same scoping, the other direction: an `Origin`/`Terminate` stop (no
    /// two-sided booked call to begin with -- `CallingPointKind`'s own doc
    /// comment) also keeps the old behavior on a PASS.
    #[test]
    fn overlay_movement_events_still_sets_actual_times_for_a_pass_at_an_origin() {
        use schedule_query::CallingPointKind::Origin;
        let mut stops = vec![stop_at("WAT", Origin)];
        let events = vec![event("WAT", "PASS", "2026-09-14T09:12:00Z")];

        overlay_movement_events(&mut stops, &events);

        let expected: Option<DateTime<Utc>> = "2026-09-14T09:12:00Z".parse().ok();
        assert_eq!(stops[0].actual_arrival, expected);
        assert_eq!(stops[0].actual_departure, expected);
    }

    /// DS-638: when a DEPARTURE wins a stop's visit, the visit's own ARRIVAL
    /// actual is kept, so both actual times show once the train has left. The
    /// winner is unchanged: `lastEventType`, `variationStatus`, the delay and
    /// its basis stay on the departure.
    #[test]
    fn a_departure_that_wins_keeps_the_visits_arrival_actual() {
        use schedule_query::CallingPointKind::{Intermediate, Origin, Terminate};
        let mut stops = vec![
            stop_at("AAA", Origin),
            stop_at("BBB", Intermediate),
            stop_at("CCC", Terminate),
        ];
        let mut arrival = event("BBB", "ARRIVAL", "2026-09-14T09:20:00Z");
        arrival.actual_timestamp = Some("2026-09-14T09:22:00Z".parse().unwrap());
        arrival.variation_status = Some("LATE".into());
        let mut departure = event("BBB", "DEPARTURE", "2026-09-14T09:21:00Z");
        departure.actual_timestamp = Some("2026-09-14T09:27:00Z".parse().unwrap());
        departure.gbtt_timestamp = Some("2026-09-14T09:21:00Z".parse().unwrap());
        departure.variation_status = Some("LATE".into());
        let events = vec![
            event("AAA", "DEPARTURE", "2026-09-14T09:00:00Z"),
            arrival,
            departure,
        ];

        overlay_movement_events(&mut stops, &events);

        let bbb = &stops[1];
        assert_eq!(bbb.actual_arrival, "2026-09-14T09:22:00Z".parse().ok());
        assert_eq!(bbb.actual_departure, "2026-09-14T09:27:00Z".parse().ok());
        assert!(bbb.actual_arrival_is_actual && bbb.actual_departure_is_actual);
        assert_eq!(bbb.last_event_type.as_deref(), Some("DEPARTURE"));
        assert_eq!(bbb.delay_minutes, Some(6), "measured on the departure");
        assert_eq!(
            bbb.delay_basis,
            Some(common::public_delay::DelayBasis::Public)
        );
        // The origin never arrived; nothing was reported at the terminus.
        assert_eq!(stops[0].actual_arrival, None);
        assert!(!stops[0].actual_arrival_is_actual);
        assert_eq!(stops[2].actual_arrival, None);
    }

    /// DS-638: the same across a split dwell (an ARRIVAL group, a long wait,
    /// then the DEPARTURE group, rejoined by `rejoin_split_dwells`), where
    /// the arrival is not the winner and not adjacent in time.
    #[test]
    fn a_split_dwell_keeps_its_arrival_actual_when_the_departure_wins() {
        use schedule_query::CallingPointKind::{Intermediate, Origin, Terminate};
        let mut stops = vec![
            stop_at("AAA", Origin),
            stop_at("BBB", Intermediate),
            stop_at("AAA", Intermediate),
            stop_at("CCC", Terminate),
        ];
        let events = vec![
            event("AAA", "DEPARTURE", "2026-09-14T09:00:00Z"),
            event("BBB", "ARRIVAL", "2026-09-14T09:20:00Z"),
            // Held at BBB for forty minutes.
            event("BBB", "DEPARTURE", "2026-09-14T10:00:00Z"),
        ];

        overlay_movement_events(&mut stops, &events);

        assert_eq!(stops[1].actual_arrival, "2026-09-14T09:20:00Z".parse().ok());
        assert_eq!(
            stops[1].actual_departure,
            "2026-09-14T10:00:00Z".parse().ok()
        );
        assert_eq!(stops[1].last_event_type.as_deref(), Some("DEPARTURE"));
        assert!(!confirmed_final_arrival(&stops));
    }

    /// DS-638: a revisit is not a dwell. A loop's origin keeps no arrival
    /// from the terminus's report, a departure-then-arrival pair at one
    /// station stays two visits, and a PASS at a booked calling point still
    /// sets neither actual.
    #[test]
    fn keeping_the_arrival_never_borrows_from_another_visit_or_a_booked_pass() {
        use schedule_query::CallingPointKind::Intermediate;
        let mut loop_stops = kingston_loop_stops();
        overlay_movement_events(
            &mut loop_stops,
            &[
                event("WAT", "DEPARTURE", "2026-09-14T06:28:00Z"),
                event("WAT", "ARRIVAL", "2026-09-14T07:49:00Z"),
            ],
        );
        assert_eq!(loop_stops[0].actual_arrival, None);
        assert!(!loop_stops[0].actual_arrival_is_actual);
        assert!(loop_stops[5].actual_arrival.is_some());
        assert_eq!(loop_stops[5].actual_departure, None);

        // A PASS alone at a two-sided booked stop sets neither actual.
        let mut booked = vec![JourneyStop {
            timetable: StopTimetable {
                working_minute_arrival: Some("2026-09-14T09:10:00Z".parse().unwrap()),
                working_minute_departure: Some("2026-09-14T09:11:00Z".parse().unwrap()),
                ..StopTimetable::default()
            },
            ..stop_at("SLO", Intermediate)
        }];
        overlay_movement_events(&mut booked, &[event("SLO", "PASS", "2026-09-14T09:12:00Z")]);
        assert_eq!(booked[0].actual_arrival, None);
        assert_eq!(booked[0].actual_departure, None);
        assert!(!booked[0].actual_arrival_is_actual && !booked[0].actual_departure_is_actual);
    }

    /// `actualArrivalIsActual`/`actualDepartureIsActual` are true exactly
    /// when the matching `actual*` was set from a TRUST movement (DS-638):
    /// an arrival sets only the arrival flag, a departure only the departure
    /// one, a PASS at a non-booked point both, a PASS at a booked calling
    /// point neither, a report with no actual time neither, and a stop with
    /// no report (or only an estimate) neither.
    #[test]
    fn overlay_movement_events_flags_exactly_the_actuals_it_set() {
        use schedule_query::CallingPointKind::{Intermediate, Origin, Terminate};
        let booked = || StopTimetable {
            working_minute_arrival: Some("2026-09-14T09:10:00Z".parse().unwrap()),
            working_minute_departure: Some("2026-09-14T09:11:00Z".parse().unwrap()),
            ..StopTimetable::default()
        };
        let mut untimed = event("UNT", "DEPARTURE", "2026-09-14T09:30:00Z");
        untimed.actual_timestamp = None;
        let mut stops = vec![
            stop_at("DEP", Origin),
            stop_at("PAS", Intermediate),
            JourneyStop {
                timetable: booked(),
                ..stop_at("BKD", Intermediate)
            },
            stop_at("UNT", Intermediate),
            stop_at("NON", Intermediate),
            stop_at("ARR", Terminate),
        ];
        let events = vec![
            event("DEP", "DEPARTURE", "2026-09-14T09:02:00Z"),
            event("PAS", "PASS", "2026-09-14T09:03:00Z"),
            event("BKD", "PASS", "2026-09-14T09:04:00Z"),
            untimed,
            event("ARR", "ARRIVAL", "2026-09-14T09:40:00Z"),
        ];

        overlay_movement_events(&mut stops, &events);
        apply_delay_estimates(&mut stops, Some(3));

        let flags = |index: usize| {
            (
                stops[index].actual_arrival_is_actual,
                stops[index].actual_departure_is_actual,
            )
        };
        assert_eq!(flags(0), (false, true), "a departure");
        assert_eq!(flags(1), (true, true), "a pass at a non-booked point");
        assert_eq!(flags(2), (false, false), "a pass at a booked calling point");
        assert_eq!(flags(3), (false, false), "a report with no actual time");
        assert_eq!(flags(4), (false, false), "no report");
        assert_eq!(flags(5), (true, false), "an arrival");
        // The flag always agrees with the field it describes, and an
        // estimate never sets it.
        for stop in &stops {
            assert_eq!(stop.actual_arrival_is_actual, stop.actual_arrival.is_some());
            assert_eq!(
                stop.actual_departure_is_actual,
                stop.actual_departure.is_some()
            );
        }
    }

    /// THE PASSING-POINT BUG. A schedule that runs through Watford Junction
    /// without stopping (a pass time only) plus a TRUST PASS there: the row
    /// must stay a passing point -- no booked time backfilled from TRUST's
    /// planned time, `stopStatus` `Unknown` -- so the stop list keeps it out,
    /// while the PASS still records the train's progress and delay there.
    #[test]
    fn a_pass_at_a_passing_point_records_progress_but_never_makes_it_a_stop() {
        let service_date: NaiveDate = "2026-10-01".parse().unwrap();
        let raw: Vec<RawCallingPoint> = serde_json::from_value(serde_json::json!([
            { "tiploc": "EUSTON ", "kind": "Origin", "bookedDeparture": "20:16:00",
              "publicDeparture": "20:16:00" },
            { "tiploc": "WATFDJ ", "kind": "Intermediate", "workingPass": "20:31:00" },
            { "tiploc": "MKNSCEN", "kind": "Intermediate",
              "bookedArrival": "20:50:00", "bookedDeparture": "20:52:00",
              "publicArrival": "20:50:00", "publicDeparture": "20:52:00" },
            { "tiploc": "WVRMPTN", "kind": "Terminate", "bookedArrival": "21:40:00",
              "publicArrival": "21:40:00" }
        ]))
        .unwrap();
        let tiploc_to_crs: HashMap<String, String> = [
            ("EUSTON", "EUS"),
            ("WATFDJ", "WFJ"),
            ("MKNSCEN", "MKC"),
            ("WVRMPTN", "WVH"),
        ]
        .into_iter()
        .map(|(tiploc, crs)| (tiploc.to_string(), crs.to_string()))
        .collect();
        let mut stops = stops_from_calling_points(&raw, &tiploc_to_crs, service_date);
        let at = |s: &str| Some(s.parse::<DateTime<Utc>>().unwrap());
        let mut departed = event("EUS", "DEPARTURE", "2026-10-01T19:16:00Z");
        departed.actual_timestamp = at("2026-10-01T19:17:00Z");
        let mut passed = event("WFJ", "PASS", "2026-10-01T19:31:00Z");
        passed.actual_timestamp = at("2026-10-01T19:35:00Z");

        overlay_movement_events(&mut stops, &[departed, passed]);
        apply_stop_status(&mut stops, &[]);
        apply_delay_estimates(&mut stops, Some(4));

        let watford = &stops[1];
        assert!(watford.timetable.passing_point);
        assert_eq!(
            (
                watford.timetable.working_minute_arrival,
                watford.timetable.working_minute_departure
            ),
            (None, None),
            "TRUST's planned pass time must not become a booked call"
        );
        assert_eq!(watford.stop_status, StopStatus::Unknown);
        assert_eq!(watford.last_event_type.as_deref(), Some("PASS"));
        assert_eq!(watford.actual_arrival, at("2026-10-01T19:35:00Z"));
        assert_eq!(watford.actual_departure, at("2026-10-01T19:35:00Z"));
        assert_eq!(
            watford.delay_minutes,
            Some(4),
            "the pass still measures the delay"
        );
        assert!(
            stops
                .iter()
                .enumerate()
                .all(|(index, stop)| stop.timetable.passing_point == (index == 1))
        );

        // The later booked stop is forecast from the delay the pass reported.
        assert_eq!(stops[2].estimated_arrival, at("2026-10-01T19:54:00Z"));
        assert_eq!(stops[2].stop_status, StopStatus::Scheduled);

        let wire = serde_json::to_value(&stops).unwrap();
        assert_eq!(wire[1]["passingPoint"], serde_json::json!(true));
        assert_eq!(wire[1]["scheduledArrival"], serde_json::Value::Null);
        assert_eq!(wire[2]["passingPoint"], serde_json::json!(false));
    }

    /// An unbooked stop TRUST reports as an ARRIVAL (the train was held at
    /// a signal by the junction) is still a passing point, not a call.
    #[test]
    fn an_arrival_at_a_passing_point_does_not_backfill_a_booked_time() {
        use schedule_query::CallingPointKind::Intermediate;
        let mut stops = vec![JourneyStop {
            timetable: StopTimetable {
                working_minute_arrival: None,
                working_minute_departure: Some("2026-09-14T09:11:00Z".parse().unwrap()),
                passing_point: true,
                ..StopTimetable::default()
            },
            ..stop_at("WFJ", Intermediate)
        }];
        let events = vec![event("WFJ", "ARRIVAL", "2026-10-01T19:31:00Z")];

        overlay_movement_events(&mut stops, &events);

        assert_eq!(stops[0].timetable.working_minute_arrival, None);
        assert!(stops[0].actual_arrival.is_some());
    }

    // --- `apply_stop_status` (the "Skipped" follow-up) ---

    /// A booked calling point exactly like
    /// `overlay_movement_events_does_not_set_actual_times_for_a_pass_at_a_booked_stop`
    /// -- TRUST reported a PASS, and Darwin's own snapshot says nothing
    /// (empty `skipped_stations`). `StopStatus::Skipped` from the TRUST
    /// signal alone, softly-worded provenance (`SkipSource::Trust`), and
    /// `delay_minutes` -- which the PASS event's own actual-vs-planned diff
    /// populated -- is cleared per this function's own documented decision.
    #[test]
    fn apply_stop_status_marks_a_trust_pass_only_booked_stop_skipped_with_trust_source() {
        use schedule_query::CallingPointKind::Intermediate;
        let mut stops = vec![JourneyStop {
            timetable: StopTimetable {
                working_minute_arrival: Some("2026-09-14T09:10:00Z".parse().unwrap()),
                working_minute_departure: Some("2026-09-14T09:11:00Z".parse().unwrap()),
                ..StopTimetable::default()
            },
            ..stop_at("SLO", Intermediate)
        }];
        let events = vec![event("SLO", "PASS", "2026-09-14T09:12:00Z")];
        overlay_movement_events(&mut stops, &events);

        apply_stop_status(&mut stops, &[]);

        assert_eq!(stops[0].stop_status, StopStatus::Skipped);
        assert_eq!(stops[0].skip_source, Some(SkipSource::Trust));
        assert_eq!(
            stops[0].delay_minutes, None,
            "a skipped stop's delay_minutes must be suppressed, even though the PASS event \
             populated it"
        );
    }

    /// The Darwin-explicit counterpart: no TRUST event at all for this
    /// stop (a train that hasn't reached it yet, per real-time data), but
    /// the train's own captured Darwin snapshot names this CRS as skipped
    /// today. Must still be `Skipped`, sourced to `SkipSource::Darwin`
    /// alone -- this is the whole reason `skipped_stations` is threaded
    /// into this function at all, independent of any TRUST signal.
    #[test]
    fn apply_stop_status_marks_a_darwin_only_skip_skipped_with_darwin_source() {
        use schedule_query::CallingPointKind::Intermediate;
        let mut stops = vec![JourneyStop {
            timetable: StopTimetable {
                working_minute_arrival: Some("2026-09-14T09:10:00Z".parse().unwrap()),
                working_minute_departure: Some("2026-09-14T09:11:00Z".parse().unwrap()),
                ..StopTimetable::default()
            },
            ..stop_at("SLO", Intermediate)
        }];

        apply_stop_status(&mut stops, &["SLO".to_string()]);

        assert_eq!(stops[0].stop_status, StopStatus::Skipped);
        assert_eq!(stops[0].skip_source, Some(SkipSource::Darwin));
        assert_eq!(stops[0].delay_minutes, None);
    }

    /// Darwin's own captured snapshot named this CRS as skipped, but TRUST
    /// has since reported a genuine ARRIVAL there (not a PASS). Because
    /// `skipped_stations` is captured once at pin time and never refreshed
    /// (see `apply_stop_status`'s own doc comment), a train predicted to
    /// skip a station at pin time can still genuinely call there later --
    /// and that confirmed live call must win over the stale Darwin
    /// prediction. Must be `Called`, not `Skipped`, with `skip_source`
    /// staying `None`.
    #[test]
    fn apply_stop_status_prefers_a_confirmed_trust_arrival_over_a_stale_darwin_skip() {
        use schedule_query::CallingPointKind::Intermediate;
        let mut stops = vec![JourneyStop {
            timetable: StopTimetable {
                working_minute_arrival: Some("2026-09-14T09:10:00Z".parse().unwrap()),
                working_minute_departure: Some("2026-09-14T09:11:00Z".parse().unwrap()),
                ..StopTimetable::default()
            },
            ..stop_at("SLO", Intermediate)
        }];
        let events = vec![event("SLO", "ARRIVAL", "2026-09-14T09:10:30Z")];
        overlay_movement_events(&mut stops, &events);

        apply_stop_status(&mut stops, &["SLO".to_string()]);

        assert_eq!(stops[0].stop_status, StopStatus::Called);
        assert_eq!(stops[0].skip_source, None);
    }

    /// Both signals agreeing -- a real TRUST PASS AND Darwin's own
    /// snapshot naming the same CRS -- sources to `SkipSource::Both`, not
    /// silently collapsed into either single-source variant.
    #[test]
    fn apply_stop_status_marks_agreeing_signals_skipped_with_both_source() {
        use schedule_query::CallingPointKind::Intermediate;
        let mut stops = vec![JourneyStop {
            timetable: StopTimetable {
                working_minute_arrival: Some("2026-09-14T09:10:00Z".parse().unwrap()),
                working_minute_departure: Some("2026-09-14T09:11:00Z".parse().unwrap()),
                ..StopTimetable::default()
            },
            ..stop_at("SLO", Intermediate)
        }];
        let events = vec![event("SLO", "PASS", "2026-09-14T09:12:00Z")];
        overlay_movement_events(&mut stops, &events);

        apply_stop_status(&mut stops, &["SLO".to_string()]);

        assert_eq!(stops[0].stop_status, StopStatus::Skipped);
        assert_eq!(stops[0].skip_source, Some(SkipSource::Both));
    }

    /// The ordinary, overwhelmingly common case: a booked stop the train
    /// genuinely called at (a reported ARRIVAL), with no skip signal from
    /// either source. Must be `Called`, never `Skipped`, and `skip_source`
    /// stays `None`.
    #[test]
    fn apply_stop_status_marks_a_normal_called_stop_called_with_no_skip_source() {
        use schedule_query::CallingPointKind::Intermediate;
        let mut stops = vec![JourneyStop {
            timetable: StopTimetable {
                working_minute_arrival: Some("2026-09-14T09:10:00Z".parse().unwrap()),
                working_minute_departure: Some("2026-09-14T09:11:00Z".parse().unwrap()),
                ..StopTimetable::default()
            },
            ..stop_at("SLO", Intermediate)
        }];
        let events = vec![event("SLO", "ARRIVAL", "2026-09-14T09:10:30Z")];
        overlay_movement_events(&mut stops, &events);

        apply_stop_status(&mut stops, &[]);

        assert_eq!(stops[0].stop_status, StopStatus::Called);
        assert_eq!(stops[0].skip_source, None);
        assert!(
            stops[0].delay_minutes.is_some(),
            "a genuinely-called stop's real delay_minutes must NOT be cleared -- only a \
             skipped stop's is"
        );
    }

    /// The case this whole feature must not get wrong in the other
    /// direction: a booked stop with NO signal at all yet (no TRUST event,
    /// not in Darwin's snapshot) must be `Scheduled` -- "hasn't happened
    /// yet" is not the same fact as "confirmed skipped", and conflating
    /// them would falsely accuse an ordinary future stop of being skipped.
    #[test]
    fn apply_stop_status_leaves_a_not_yet_reached_booked_stop_as_scheduled_not_skipped() {
        use schedule_query::CallingPointKind::Intermediate;
        let mut stops = vec![JourneyStop {
            timetable: StopTimetable {
                working_minute_arrival: Some("2026-09-14T09:10:00Z".parse().unwrap()),
                working_minute_departure: Some("2026-09-14T09:11:00Z".parse().unwrap()),
                ..StopTimetable::default()
            },
            ..stop_at("SLO", Intermediate)
        }];

        apply_stop_status(&mut stops, &[]);

        assert_eq!(stops[0].stop_status, StopStatus::Scheduled);
        assert_eq!(stops[0].skip_source, None);
    }

    /// The `Unknown` gate: an `Origin`/`Terminate` stop, or an
    /// `Intermediate` one missing a scheduled time, is never eligible for
    /// `Skipped` at all -- even a matching Darwin `skipped_stations` entry
    /// must not flip it, because `overlay_movement_events`'s own
    /// `booked_calling_point` gate (the one this function mirrors exactly)
    /// would never have suppressed `actual_arrival`/`actual_departure` for
    /// it in the first place.
    #[test]
    fn apply_stop_status_leaves_a_non_booked_stop_unknown_even_with_a_matching_darwin_entry() {
        use schedule_query::CallingPointKind::Origin;
        let mut stops = vec![stop_at("WAT", Origin)];

        apply_stop_status(&mut stops, &["WAT".to_string()]);

        assert_eq!(stops[0].stop_status, StopStatus::Unknown);
        assert_eq!(stops[0].skip_source, None);
    }

    #[test]
    fn apply_origin_platform_attaches_platform_to_the_origin_stop_only() {
        use schedule_query::CallingPointKind::{Intermediate, Origin, Terminate};
        let mut stops = vec![
            stop_at("WAT", Origin),
            stop_at("CLJ", Intermediate),
            stop_at("WOK", Terminate),
        ];

        apply_origin_platform(&mut stops, Some("6"), Some("6"));

        assert_eq!(stops[0].platform, Some("6".to_string()));
        assert_eq!(stops[0].planned_platform, Some("6".to_string()));
        assert!(!stops[0].platform_changed);
        assert_eq!(stops[0].platform_status, Some(PlatformStatus::Active));
        // Every other stop is genuinely unknown -- Darwin has no
        // per-calling-point platform signal for the rest of the route.
        assert_eq!(stops[1].platform, None);
        assert_eq!(stops[1].platform_status, None);
        assert_eq!(stops[2].platform, None);
    }

    #[test]
    fn apply_origin_platform_flags_a_changed_platform_with_a_non_colour_boolean_signal() {
        use schedule_query::CallingPointKind::Origin;
        let mut stops = vec![stop_at("WAT", Origin)];

        apply_origin_platform(&mut stops, Some("9"), Some("6"));

        assert_eq!(stops[0].platform, Some("9".to_string()));
        assert_eq!(stops[0].planned_platform, Some("6".to_string()));
        assert!(stops[0].platform_changed);
    }

    #[test]
    fn apply_origin_platform_is_a_no_op_when_no_platform_was_ever_captured() {
        use schedule_query::CallingPointKind::Origin;
        let mut stops = vec![stop_at("WAT", Origin)];

        apply_origin_platform(&mut stops, None, None);

        assert_eq!(stops[0].platform, None);
        assert_eq!(stops[0].planned_platform, None);
        assert!(!stops[0].platform_changed);
    }

    #[test]
    fn apply_origin_platform_leaves_every_stop_alone_when_there_is_no_origin_stop() {
        // Defensive: a stop list built from the fallback
        // `schedule_destination_departures` source can legitimately have no
        // `Origin`-kinded stop (see `build_journey_stops`'s fallback
        // branch) -- this must not panic, and must leave every stop
        // untouched.
        use schedule_query::CallingPointKind::Intermediate;
        let mut stops = vec![stop_at("CLJ", Intermediate)];

        apply_origin_platform(&mut stops, Some("6"), Some("6"));

        assert_eq!(stops[0].platform, None);
    }

    #[test]
    fn apply_origin_platform_first_seen_platform_is_not_flagged_as_changed() {
        // No history yet (`planned_platform: None`) -- must not read as
        // "changed", same posture as
        // `station_departure_json_platform_known_only_currently_is_not_flagged_as_changed`
        // in `render.rs`.
        use schedule_query::CallingPointKind::Origin;
        let mut stops = vec![stop_at("WAT", Origin)];

        apply_origin_platform(&mut stops, Some("6"), None);

        assert_eq!(stops[0].platform, Some("6".to_string()));
        assert_eq!(stops[0].planned_platform, None);
        assert!(!stops[0].platform_changed);
    }

    /// The inverse, and the reason a "has it finished?" check can't just
    /// read the last stop's timestamps blind: while a loop train is still
    /// out on the circuit, the CRS-keyed overlay put its ORIGIN departure
    /// on the TERMINUS row, which read as "the train is at its final stop".
    #[test]
    fn assign_events_to_stops_leaves_a_loops_terminus_unreported_until_the_train_returns() {
        let stops = kingston_loop_stops();
        let events = vec![
            event("WAT", "DEPARTURE", "2026-09-14T06:28:00Z"),
            event("CLJ", "DEPARTURE", "2026-09-14T06:37:00Z"),
        ];

        let assignment = assign_events_to_stops(&stops, &events);

        assert_eq!(assignment[0], Some(0), "the origin's own departure");
        assert_eq!(assignment[1], Some(1), "the first call at Clapham Junction");
        assert_eq!(
            assignment[4], None,
            "the second call at Clapham Junction hasn't happened yet"
        );
        assert_eq!(
            assignment[5], None,
            "nothing has been reported at the terminus -- the train is still out on the loop"
        );
    }

    /// A CRS visited twice that is NOT the terminus: the two calls at
    /// Clapham Junction, an hour apart, must not share one event either.
    #[test]
    fn assign_events_to_stops_separates_two_calls_at_one_intermediate_station() {
        let stops = kingston_loop_stops();
        let events = vec![
            event("CLJ", "ARRIVAL", "2026-09-14T06:36:00Z"),
            event("CLJ", "DEPARTURE", "2026-09-14T06:37:00Z"),
            event("KNG", "DEPARTURE", "2026-09-14T06:59:00Z"),
            event("CLJ", "ARRIVAL", "2026-09-14T07:35:00Z"),
        ];

        let assignment = assign_events_to_stops(&stops, &events);

        assert_eq!(
            assignment[1],
            Some(1),
            "the FIRST call keeps its own latest report (the 06:37 departure)"
        );
        assert_eq!(
            assignment[4],
            Some(3),
            "the SECOND call gets the 07:35 arrival, not the first call's departure"
        );
    }

    /// Regression: a station called at exactly once still collapses to its
    /// single latest-reported event -- the `DISTINCT ON (UPPER(loc_crs))
    /// ORDER BY received_at DESC` behaviour this replaced, unchanged.
    #[test]
    fn assign_events_to_stops_collapses_a_single_call_to_its_latest_event() {
        use schedule_query::CallingPointKind::{Origin, Terminate};
        let stops = vec![stop_at("RDG", Origin), stop_at("PAD", Terminate)];
        let events = vec![
            event("RDG", "ARRIVAL", "2026-09-14T09:15:00Z"),
            event("RDG", "DEPARTURE", "2026-09-14T09:20:00Z"),
        ];

        let assignment = assign_events_to_stops(&stops, &events);

        assert_eq!(assignment, vec![Some(1), None]);
    }

    /// Regression: an ordinary A-to-B journey is assigned exactly as it
    /// always was, one event per stop, in order.
    #[test]
    fn assign_events_to_stops_handles_a_plain_non_loop_journey() {
        use schedule_query::CallingPointKind::{Intermediate, Origin, Terminate};
        let stops = vec![
            stop_at("RDG", Origin),
            stop_at("SLO", Intermediate),
            stop_at("PAD", Terminate),
        ];
        let events = vec![
            event("RDG", "DEPARTURE", "2026-09-14T09:00:00Z"),
            event("SLO", "PASS", "2026-09-14T09:12:00Z"),
            event("PAD", "ARRIVAL", "2026-09-14T09:30:00Z"),
        ];

        let assignment = assign_events_to_stops(&stops, &events);

        assert_eq!(assignment, vec![Some(0), Some(1), Some(2)]);
    }

    /// Regression, design doc §3.3: an event for a location no stop
    /// carries (an unscheduled diversion, or a STANOX that translated to a
    /// CRS neither schedule source names) is silently merged into nothing
    /// -- never onto the nearest stop.
    #[test]
    fn assign_events_to_stops_drops_an_event_for_a_crs_the_journey_never_calls_at() {
        use schedule_query::CallingPointKind::{Origin, Terminate};
        let stops = vec![stop_at("RDG", Origin), stop_at("PAD", Terminate)];
        let events = vec![
            event("RDG", "DEPARTURE", "2026-09-14T09:00:00Z"),
            event("ZZZ", "PASS", "2026-09-14T09:10:00Z"),
        ];

        let assignment = assign_events_to_stops(&stops, &events);

        assert_eq!(assignment, vec![Some(0), None]);
    }

    /// A straggling report for a station the train has already left lands
    /// back on THAT station, rather than being dropped or dragged forward
    /// -- the `rposition` fallback. `RDG` appears once here, so the only
    /// candidate is behind the cursor.
    #[test]
    fn assign_events_to_stops_puts_a_straggling_report_back_on_the_stop_it_names() {
        use schedule_query::CallingPointKind::{Intermediate, Origin, Terminate};
        let stops = vec![
            stop_at("RDG", Origin),
            stop_at("SLO", Intermediate),
            stop_at("PAD", Terminate),
        ];
        let events = vec![
            event("RDG", "DEPARTURE", "2026-09-14T09:00:00Z"),
            event("PAD", "ARRIVAL", "2026-09-14T09:30:00Z"),
            // A corrected Reading report, timestamped after the arrival at
            // Paddington -- it still describes Reading.
            event("RDG", "PASS", "2026-09-14T09:35:00Z"),
        ];

        let assignment = assign_events_to_stops(&stops, &events);

        assert_eq!(assignment, vec![Some(2), None, Some(1)]);
    }

    /// The CRS comparison is case-insensitive on both sides, same posture
    /// as every other CRS comparison in this codebase -- the SQL upper-cases
    /// `loc_crs`, but a unit caller (or a future source) may not.
    #[test]
    fn assign_events_to_stops_matches_crs_case_insensitively() {
        use schedule_query::CallingPointKind::{Origin, Terminate};
        let stops = vec![stop_at("rdg", Origin), stop_at("PAD", Terminate)];
        let events = vec![event("RDG", "DEPARTURE", "2026-09-14T09:00:00Z")];

        assert_eq!(assign_events_to_stops(&stops, &events), vec![Some(0), None]);
    }

    /// REVIEW FINDING, and the nastiest case here: a DUPLICATE of the
    /// origin's own departure must not be read as "the train departed a
    /// second time" and walked forward onto the terminus -- which would
    /// re-create, from a duplicate, the very bug this function exists to
    /// fix.
    ///
    /// Duplicates are routine in this data model, not hypothetical.
    /// `trust_schema::dedup::dedup_key` hashes `loc_stanox`, which the live
    /// consumer supplies and
    /// `trust_event_backlog_match::replay_backlog_history` explicitly does
    /// not, so one real event written down both paths lands as two
    /// `train_movement_events` rows under two different dedup keys.
    #[test]
    fn assign_events_to_stops_keeps_a_duplicated_origin_departure_off_the_terminus() {
        let stops = kingston_loop_stops();
        let events = vec![
            event("WAT", "DEPARTURE", "2026-09-14T06:28:00Z"),
            // The same real-world departure, written again by the other
            // ingest path a few seconds later.
            event("WAT", "DEPARTURE", "2026-09-14T06:28:04Z"),
        ];

        let assignment = assign_events_to_stops(&stops, &events);

        assert_eq!(
            assignment[0],
            Some(1),
            "both reports are the origin's one departure; the later-received one wins"
        );
        assert_eq!(
            assignment[5], None,
            "the train is still sitting at Waterloo -- nothing may reach the terminus"
        );
    }

    /// REVIEW FINDING: a corrected report of a type a stop has already
    /// recorded, while that visit is still open (no departure yet), must be
    /// APPLIED, not dropped.
    #[test]
    fn assign_events_to_stops_applies_a_corrected_repeat_of_an_already_recorded_type() {
        use schedule_query::CallingPointKind::{Origin, Terminate};
        let stops = vec![stop_at("RDG", Origin), stop_at("PAD", Terminate)];
        let events = vec![
            event("RDG", "ARRIVAL", "2026-09-14T09:15:00Z"),
            event("RDG", "ARRIVAL", "2026-09-14T09:16:00Z"),
        ];

        assert_eq!(assign_events_to_stops(&stops, &events), vec![Some(1), None]);
    }

    /// REVIEW FINDING, and the reason grouping and winner-selection use
    /// DIFFERENT orderings: the winner within a visit is the
    /// latest-RECEIVED report, exactly as the old `ORDER BY received_at
    /// DESC` collapse chose it. A correction that revises a timestamp
    /// BACKWARDS still supersedes the original, even though it now sorts
    /// earlier by instant.
    #[test]
    fn assign_events_to_stops_lets_the_latest_received_report_win_even_if_it_moves_time_backwards()
    {
        use schedule_query::CallingPointKind::{Origin, Terminate};
        let stops = vec![stop_at("RDG", Origin), stop_at("PAD", Terminate)];
        let events = vec![
            event("RDG", "DEPARTURE", "2026-09-14T09:20:00Z"),
            // Received second, but reporting an EARLIER actual time.
            event("RDG", "DEPARTURE", "2026-09-14T09:18:00Z"),
        ];

        assert_eq!(
            assign_events_to_stops(&stops, &events),
            vec![Some(1), None],
            "received order picks the winner; timestamps only group visits"
        );
    }

    /// The revisit gap comes from the SCHEDULE, not from one hard-coded
    /// number: two calls booked only 20 minutes apart (closer together than
    /// `DEFAULT_REVISIT_GAP`) still split correctly, because half their own
    /// booked interval is the threshold.
    #[test]
    fn assign_events_to_stops_derives_the_revisit_gap_from_the_schedule() {
        use schedule_query::CallingPointKind::{Intermediate, Origin, Terminate};
        let scheduled = |mut stop: JourneyStop, at: &str| {
            stop.timetable.working_minute_arrival = Some(at.parse().unwrap());
            stop
        };
        let stops = vec![
            scheduled(stop_at("AAA", Origin), "2026-09-14T09:00:00Z"),
            scheduled(stop_at("BBB", Intermediate), "2026-09-14T09:10:00Z"),
            scheduled(stop_at("AAA", Intermediate), "2026-09-14T09:20:00Z"),
            scheduled(stop_at("CCC", Terminate), "2026-09-14T09:30:00Z"),
        ];
        let events = vec![
            event("AAA", "ARRIVAL", "2026-09-14T09:00:00Z"),
            event("AAA", "DEPARTURE", "2026-09-14T09:01:00Z"),
            event("BBB", "DEPARTURE", "2026-09-14T09:11:00Z"),
            event("AAA", "ARRIVAL", "2026-09-14T09:20:00Z"),
        ];

        let assignment = assign_events_to_stops(&stops, &events);

        assert_eq!(assignment[0], Some(1), "the first call's own departure");
        assert_eq!(assignment[1], Some(2));
        assert_eq!(
            assignment[2],
            Some(3),
            "a 19-minute gap is a second visit here, because the schedule says these two calls are \
             20 minutes apart -- DEFAULT_REVISIT_GAP alone would have merged them"
        );
        assert_eq!(assignment[3], None);
    }

    /// A station called at THREE times, each with its own arrival and
    /// departure, resolves to three separate visits in order.
    #[test]
    fn assign_events_to_stops_separates_three_calls_at_one_station() {
        use schedule_query::CallingPointKind::{Intermediate, Origin, Terminate};
        let stops = vec![
            stop_at("AAA", Origin),
            stop_at("BBB", Intermediate),
            stop_at("AAA", Intermediate),
            stop_at("CCC", Intermediate),
            stop_at("AAA", Terminate),
        ];
        let events = vec![
            event("AAA", "DEPARTURE", "2026-09-14T09:00:00Z"),
            event("BBB", "DEPARTURE", "2026-09-14T09:30:00Z"),
            event("AAA", "ARRIVAL", "2026-09-14T10:00:00Z"),
            event("AAA", "DEPARTURE", "2026-09-14T10:02:00Z"),
            event("CCC", "DEPARTURE", "2026-09-14T10:30:00Z"),
            event("AAA", "ARRIVAL", "2026-09-14T11:00:00Z"),
        ];

        let assignment = assign_events_to_stops(&stops, &events);

        assert_eq!(
            assignment,
            vec![Some(0), Some(1), Some(3), Some(4), Some(5)],
            "three visits to AAA, one per call, the middle one keeping its own departure"
        );
    }

    /// An event carrying neither an actual nor a planned timestamp can't be
    /// placed by time, so it joins the last visit -- keeping the old
    /// "latest reported event wins" behaviour rather than inventing a
    /// position for it.
    #[test]
    fn assign_events_to_stops_folds_an_untimed_report_into_the_latest_visit() {
        use schedule_query::CallingPointKind::{Origin, Terminate};
        let stops = vec![stop_at("RDG", Origin), stop_at("PAD", Terminate)];
        let untimed = queries::MovementEventRow {
            loc_crs: "RDG".to_string(),
            event_type: Some("DEPARTURE".to_string()),
            planned_timestamp: None,
            actual_timestamp: None,
            variation_status: None,
            gbtt_timestamp: None,
            platform: None,
        };
        let events = vec![event("RDG", "ARRIVAL", "2026-09-14T09:15:00Z"), untimed];

        assert_eq!(assign_events_to_stops(&stops, &events), vec![Some(1), None]);
    }

    /// An event with no `event_type` at all is still assigned (the overlay
    /// loop's own `_ => {}` arm then declines to derive any times from it)
    /// -- grouping never depends on the type.
    #[test]
    fn assign_events_to_stops_still_places_an_event_with_no_type() {
        use schedule_query::CallingPointKind::{Origin, Terminate};
        let stops = vec![stop_at("RDG", Origin), stop_at("PAD", Terminate)];
        let mut typeless = event("RDG", "DEPARTURE", "2026-09-14T09:20:00Z");
        typeless.event_type = None;
        let events = vec![typeless];

        assert_eq!(assign_events_to_stops(&stops, &events), vec![Some(0), None]);
    }

    /// A stop whose TIPLOC never resolved to a CRS (eight of L82877's
    /// thirty) is never a match target and never absorbs another stop's
    /// event.
    #[test]
    fn assign_events_to_stops_skips_a_stop_with_no_resolved_crs() {
        use schedule_query::CallingPointKind::{Intermediate, Origin, Terminate};
        let stops = vec![
            stop_at("RDG", Origin),
            JourneyStop {
                crs: None,
                kind: Some(Intermediate),
                ..blank_stop()
            },
            stop_at("PAD", Terminate),
        ];
        let events = vec![
            event("RDG", "DEPARTURE", "2026-09-14T09:00:00Z"),
            event("PAD", "ARRIVAL", "2026-09-14T09:30:00Z"),
        ];

        assert_eq!(
            assign_events_to_stops(&stops, &events),
            vec![Some(0), None, Some(1)]
        );
    }

    /// A station called at three times, 60 minutes apart, where the train
    /// is held on the platform at the FIRST call for 40 minutes -- longer
    /// than the 30-minute `revisit_gap` that spacing derives. The gap alone
    /// would cut that one dwell into two visits, the surplus would consume
    /// the middle call's slot, and the middle call's ARRIVAL would cascade
    /// onto the TERMINUS -- where `confirmed_final_arrival` would read a
    /// train still sitting at its second call as having finished its
    /// journey. `rejoin_split_dwells` prevents the split in the first place.
    #[test]
    fn assign_events_to_stops_does_not_let_a_long_dwell_cascade_onto_the_terminus() {
        use schedule_query::CallingPointKind::{Intermediate, Origin, Terminate};
        let scheduled = |mut stop: JourneyStop, at: &str| {
            stop.timetable.working_minute_arrival = Some(at.parse().unwrap());
            stop
        };
        let stops = vec![
            scheduled(stop_at("AAA", Origin), "2026-09-14T09:00:00Z"),
            scheduled(stop_at("BBB", Intermediate), "2026-09-14T09:50:00Z"),
            scheduled(stop_at("AAA", Intermediate), "2026-09-14T10:00:00Z"),
            scheduled(stop_at("CCC", Intermediate), "2026-09-14T10:30:00Z"),
            scheduled(stop_at("AAA", Terminate), "2026-09-14T11:00:00Z"),
        ];
        let events = vec![
            event("AAA", "ARRIVAL", "2026-09-14T09:00:00Z"),
            // Held on the platform for forty minutes.
            event("AAA", "DEPARTURE", "2026-09-14T09:40:00Z"),
            event("BBB", "DEPARTURE", "2026-09-14T09:52:00Z"),
            // The train is at its SECOND call and has not left yet. Nothing
            // at all has been reported at the terminus.
            event("AAA", "ARRIVAL", "2026-09-14T10:30:00Z"),
        ];

        let mut overlaid = stops.clone();
        overlay_movement_events(&mut overlaid, &events);

        assert_eq!(
            assign_events_to_stops(&stops, &events),
            vec![Some(1), Some(2), Some(3), None, None],
            "the 40-minute dwell is one call, so the second call keeps its own arrival"
        );
        assert!(
            !confirmed_final_arrival(&overlaid),
            "the terminus has reported nothing; the train is still running"
        );
        assert_eq!(
            apply_confirmed_arrival(Some("en_route".to_string()), Some(&overlaid)),
            Some("en_route".to_string())
        );
    }

    /// The reverse order is NOT a dwell and must stay two visits: a loop's
    /// origin DEPARTURE followed an hour later by its terminus ARRIVAL is
    /// exactly the shape `rejoin_split_dwells` must never merge.
    #[test]
    fn assign_events_to_stops_never_rejoins_a_departure_followed_by_an_arrival() {
        let stops = kingston_loop_stops();
        let events = vec![
            event("WAT", "DEPARTURE", "2026-09-14T06:28:00Z"),
            event("WAT", "ARRIVAL", "2026-09-14T07:49:00Z"),
        ];

        assert_eq!(
            assign_events_to_stops(&stops, &events),
            vec![Some(0), None, None, None, None, Some(1)]
        );
    }

    /// A station called at three times where the MIDDLE call has reported
    /// nothing yet: the reports that do exist keep their own calls, and
    /// nothing is invented for the one that is silent.
    #[test]
    fn assign_events_to_stops_tolerates_a_silent_middle_call() {
        use schedule_query::CallingPointKind::{Intermediate, Origin, Terminate};
        let stops = vec![
            stop_at("AAA", Origin),
            stop_at("BBB", Intermediate),
            stop_at("AAA", Intermediate),
            stop_at("CCC", Intermediate),
            stop_at("AAA", Terminate),
        ];
        let events = vec![
            event("AAA", "DEPARTURE", "2026-09-14T09:00:00Z"),
            event("BBB", "DEPARTURE", "2026-09-14T09:30:00Z"),
            // Nothing at all from the second call at AAA.
            event("CCC", "DEPARTURE", "2026-09-14T10:30:00Z"),
            event("AAA", "ARRIVAL", "2026-09-14T11:00:00Z"),
        ];

        assert_eq!(
            assign_events_to_stops(&stops, &events),
            vec![Some(0), Some(1), None, Some(2), Some(3)],
            "the terminus arrival still reaches the terminus past an unreported middle call"
        );
    }

    /// An untimed report is the one thing that cannot be placed in time, so
    /// it must never be allowed to go FIRST and drag the cursor with it --
    /// `Option`'s own ordering sorts `None` before every real instant, which
    /// it would have done here.
    #[test]
    fn assign_events_to_stops_never_lets_an_untimed_report_jump_the_queue() {
        let stops = kingston_loop_stops();
        let untimed_clj = queries::MovementEventRow {
            loc_crs: "CLJ".to_string(),
            event_type: Some("DEPARTURE".to_string()),
            planned_timestamp: None,
            actual_timestamp: None,
            variation_status: None,
            gbtt_timestamp: None,
            platform: None,
        };
        let events = vec![
            untimed_clj,
            event("WAT", "DEPARTURE", "2026-09-14T06:28:00Z"),
            event("KNG", "DEPARTURE", "2026-09-14T06:59:00Z"),
            event("WAT", "ARRIVAL", "2026-09-14T07:49:00Z"),
        ];

        let assignment = assign_events_to_stops(&stops, &events);

        assert_eq!(assignment[0], Some(1), "the origin keeps its own departure");
        assert_eq!(assignment[2], Some(2));
        assert_eq!(
            assignment[5],
            Some(3),
            "the terminus arrival still lands on the terminus"
        );
    }

    /// An unexplained extra visit at a station the schedule has no call left
    /// for is dropped rather than overwriting the final call -- which, at a
    /// terminus, could otherwise put another call's ARRIVAL there and make
    /// `confirmed_final_arrival` read a still-running train as finished.
    #[test]
    fn assign_events_to_stops_drops_a_surplus_visit_rather_than_overwriting_the_last_call() {
        use schedule_query::CallingPointKind::{Intermediate, Origin, Terminate};
        let stops = vec![
            stop_at("AAA", Origin),
            stop_at("BBB", Intermediate),
            stop_at("AAA", Terminate),
        ];
        let events = vec![
            event("AAA", "DEPARTURE", "2026-09-14T09:00:00Z"),
            event("BBB", "DEPARTURE", "2026-09-14T09:30:00Z"),
            event("AAA", "ARRIVAL", "2026-09-14T10:00:00Z"),
            // Empty stock running back out through the terminus an hour
            // later -- a third visit the schedule has no call for.
            event("AAA", "PASS", "2026-09-14T11:00:00Z"),
        ];

        let mut overlaid = stops.clone();
        overlay_movement_events(&mut overlaid, &events);

        assert_eq!(
            assign_events_to_stops(&stops, &events),
            vec![Some(0), Some(1), Some(2)],
            "the terminus keeps its real ARRIVAL; the unexplained fourth report is dropped"
        );
        assert!(
            confirmed_final_arrival(&overlaid),
            "the train really did arrive; a later stock move must not erase that"
        );
    }

    /// `rejoin_split_dwells`'s known limit, pinned rather than papered over:
    /// two genuinely separate calls, the first having lost its DEPARTURE
    /// report and the second its ARRIVAL, look exactly like one long dwell
    /// and are rejoined into a single visit, so one of the two calls shows
    /// nothing. What this test exists to guarantee is the BOUND on that: it
    /// costs a missing report, never an invented arrival, so the journey can
    /// still never read as finished when it isn't.
    #[test]
    fn assign_events_to_stops_rejoin_limit_costs_a_report_but_never_a_false_arrival() {
        use schedule_query::CallingPointKind::{Intermediate, Origin, Terminate};
        let stops = vec![
            stop_at("ORG", Origin),
            stop_at("AAA", Intermediate),
            stop_at("BBB", Intermediate),
            stop_at("AAA", Intermediate),
            stop_at("TRM", Terminate),
        ];
        let events = vec![
            event("ORG", "DEPARTURE", "2026-09-14T08:30:00Z"),
            // The first call at AAA loses its departure...
            event("AAA", "ARRIVAL", "2026-09-14T09:00:00Z"),
            event("BBB", "DEPARTURE", "2026-09-14T09:30:00Z"),
            // ...and the second loses its arrival.
            event("AAA", "DEPARTURE", "2026-09-14T10:01:00Z"),
        ];

        let mut overlaid = stops.clone();
        overlay_movement_events(&mut overlaid, &events);

        assert_eq!(
            assign_events_to_stops(&stops, &events),
            vec![Some(0), Some(3), Some(2), None, None],
            "the two half-reported calls rejoin into one, so the SECOND shows nothing and the \
             first carries the merged visit's latest report -- the known limit"
        );
        assert!(
            !confirmed_final_arrival(&overlaid),
            "the terminus reported nothing, and nothing may fabricate an arrival there"
        );
    }

    /// The mirror of the case above: `split_into_visits` appends an untimed
    /// report to the last group, so an untimed report of a different type
    /// can stop a rejoin that should have happened. Same bound -- the
    /// terminus ends up with an untimed winner and therefore no
    /// `actual_arrival`, so no false arrival can come of it.
    #[test]
    fn assign_events_to_stops_an_untimed_report_may_suppress_a_rejoin_but_cannot_fake_arrival() {
        use schedule_query::CallingPointKind::{Intermediate, Origin, Terminate};
        let stops = vec![
            stop_at("AAA", Origin),
            stop_at("BBB", Intermediate),
            stop_at("AAA", Intermediate),
            stop_at("CCC", Intermediate),
            stop_at("AAA", Terminate),
        ];
        let events = vec![
            event("AAA", "DEPARTURE", "2026-09-14T09:00:00Z"),
            event("BBB", "DEPARTURE", "2026-09-14T09:20:00Z"),
            event("AAA", "ARRIVAL", "2026-09-14T10:00:00Z"),
            event("AAA", "DEPARTURE", "2026-09-14T10:40:00Z"),
            queries::MovementEventRow {
                loc_crs: "AAA".to_string(),
                event_type: Some("ARRIVAL".to_string()),
                planned_timestamp: None,
                actual_timestamp: None,
                variation_status: None,
                gbtt_timestamp: None,
                platform: None,
            },
        ];

        let mut overlaid = stops.clone();
        overlay_movement_events(&mut overlaid, &events);

        assert!(
            !confirmed_final_arrival(&overlaid),
            "an untimed report carries no actual_arrival, so it can never confirm an arrival"
        );
        assert_eq!(
            apply_confirmed_arrival(Some("en_route".to_string()), Some(&overlaid)),
            Some("en_route".to_string())
        );
    }

    #[test]
    fn assign_events_to_stops_handles_empty_inputs() {
        assert_eq!(assign_events_to_stops(&[], &[]), []);
        assert_eq!(
            assign_events_to_stops(&[], &[event("RDG", "ARRIVAL", "2026-09-14T09:00:00Z")]),
            []
        );
        assert_eq!(
            assign_events_to_stops(&kingston_loop_stops(), &[]),
            vec![None; 6]
        );
    }

    // --- Sequence-anchored confirmed arrival ---

    fn arrived(stop: JourneyStop, at: &str) -> JourneyStop {
        JourneyStop {
            actual_arrival: Some(at.parse().unwrap()),
            last_event_type: Some("ARRIVAL".to_string()),
            ..stop
        }
    }

    #[test]
    fn confirmed_final_arrival_is_true_for_a_loop_that_got_back_to_its_own_origin_crs() {
        let mut stops = kingston_loop_stops();
        let last = stops.len() - 1;
        stops[last] = arrived(stops[last].clone(), "2026-09-14T07:49:00Z");

        assert!(confirmed_final_arrival(&stops));
    }

    /// The distinction the CRS-only check cannot make: an ARRIVAL at the
    /// journey's FIRST call at `WAT` is not the journey finishing, even
    /// though that stop's CRS is identical to the terminus's.
    #[test]
    fn confirmed_final_arrival_ignores_an_arrival_at_an_earlier_stop_sharing_the_terminus_crs() {
        let mut stops = kingston_loop_stops();
        stops[0] = arrived(stops[0].clone(), "2026-09-14T06:20:00Z");

        assert!(
            !confirmed_final_arrival(&stops),
            "position in the journey decides this, never the CRS code"
        );
    }

    /// Mirrors `trust_schema::journey::apply_movement`'s own rule: only an
    /// ARRIVAL confirms a finished journey. Empty stock running through the
    /// terminus's own location reports a PASS, and must not.
    #[test]
    fn confirmed_final_arrival_is_false_for_a_pass_through_the_terminus() {
        let mut stops = kingston_loop_stops();
        let last = stops.len() - 1;
        stops[last].actual_arrival = Some("2026-09-14T07:49:00Z".parse().unwrap());
        stops[last].last_event_type = Some("PASS".to_string());

        assert!(!confirmed_final_arrival(&stops));
    }

    #[test]
    fn confirmed_final_arrival_is_false_for_an_unreported_terminus_or_no_stops_at_all() {
        assert!(!confirmed_final_arrival(&kingston_loop_stops()));
        assert!(!confirmed_final_arrival(&[]));
    }

    /// The end-to-end fix for the reported bug: a stored `'en_route'` on a
    /// loop service whose terminus has a confirmed arrival now reads as
    /// `'completed'`.
    #[test]
    fn apply_confirmed_arrival_completes_a_stuck_en_route_loop_service() {
        let mut stops = kingston_loop_stops();
        let last = stops.len() - 1;
        stops[last] = arrived(stops[last].clone(), "2026-09-14T07:49:00Z");

        assert_eq!(
            apply_confirmed_arrival(Some("en_route".to_string()), Some(&stops)),
            Some("completed".to_string())
        );
    }

    #[test]
    fn apply_confirmed_arrival_leaves_a_train_that_is_genuinely_still_running_alone() {
        let stops = kingston_loop_stops();
        assert_eq!(
            apply_confirmed_arrival(Some("en_route".to_string()), Some(&stops)),
            Some("en_route".to_string())
        );
    }

    /// Upgrade-only, and only from `'en_route'`: no other status may be
    /// rewritten, and an absent timeline can never be read as evidence
    /// either way.
    #[test]
    fn apply_confirmed_arrival_never_rewrites_any_other_status() {
        let mut stops = kingston_loop_stops();
        let last = stops.len() - 1;
        stops[last] = arrived(stops[last].clone(), "2026-09-14T07:49:00Z");

        for status in ["cancelled", "awaiting_activation", "completed"] {
            assert_eq!(
                apply_confirmed_arrival(Some(status.to_string()), Some(&stops)),
                Some(status.to_string()),
                "{status} must survive the overlay untouched"
            );
        }
        assert_eq!(apply_confirmed_arrival(None, Some(&stops)), None);
        assert_eq!(
            apply_confirmed_arrival(Some("en_route".to_string()), None),
            Some("en_route".to_string()),
            "no journey timeline is not evidence a train did NOT arrive"
        );
    }
}

#[cfg(test)]
#[expect(
    clippy::too_many_lines,
    reason = "test code: scenario tests read top to bottom"
)]
mod db_tests {
    use super::*;
    use sqlx::postgres::PgPoolOptions;

    async fn connect() -> PgPool {
        let database_url =
            std::env::var("DATABASE_URL").expect("DATABASE_URL must be set to run this test");
        PgPoolOptions::new()
            .connect(&database_url)
            .await
            .expect("connect to postgres")
    }

    #[tokio::test]
    #[ignore = "requires a live database; run with `DATABASE_URL=... cargo test -p api \
                build_journey_stops_from_calling_points_json_resolves_tiploc_to_crs_and_kind \
                -- --ignored --test-threads=1`"]
    async fn build_journey_stops_from_calling_points_json_resolves_tiploc_to_crs_and_kind() {
        let pool = connect().await;
        let service_date: NaiveDate = "2026-09-08".parse().unwrap();
        let trains_id =
            crate::data::trains::find_or_create_train(&pool, "TEST-JRN-CP", service_date)
                .await
                .expect("find_or_create_train");

        queries::upsert_stanox_crs(
            &pool,
            &[
                common::StanoxCrsRecord {
                    stanox: "TEST-JRN-1".to_string(),
                    crs: "EUS".to_string(),
                    tiploc: "TEST-JRN-EUSTON".to_string(),
                    station_name: "EUSTON".to_string(),
                    source_sequence: 1,
                    change_time_minutes: None,
                },
                common::StanoxCrsRecord {
                    stanox: "TEST-JRN-2".to_string(),
                    crs: "CRE".to_string(),
                    tiploc: "TEST-JRN-CREWE".to_string(),
                    station_name: "CREWE".to_string(),
                    source_sequence: 1,
                    change_time_minutes: None,
                },
            ],
        )
        .await
        .expect("seed stanox_crs");

        let calling_points = serde_json::json!([
            {
                "tiploc": "TEST-JRN-EUSTON",
                "kind": "Origin",
                "bookedArrival": null,
                "bookedDeparture": "09:00:00",
                "isHalfMinuteArrival": false,
                "isHalfMinuteDeparture": false
            },
            {
                "tiploc": "TEST-JRN-CREWE",
                "kind": "Terminate",
                "bookedArrival": "10:30:00",
                "bookedDeparture": null,
                "isHalfMinuteArrival": false,
                "isHalfMinuteDeparture": false
            }
        ]);

        let stops = build_journey_stops(
            &pool,
            trains_id,
            "TEST-JRN-CP",
            service_date,
            Some(&calling_points),
            None,
            &[],
            None,
            None,
            None,
        )
        .await
        .expect("build_journey_stops")
        .expect("Some stops from calling_points_json");

        assert_eq!(stops.len(), 2);
        assert_eq!(stops[0].crs.as_deref(), Some("EUS"));
        assert_eq!(
            stops[0].kind,
            Some(schedule_query::CallingPointKind::Origin)
        );
        assert!(stops[0].timetable.working_minute_departure.is_some());
        assert_eq!(stops[1].crs.as_deref(), Some("CRE"));
        assert_eq!(
            stops[1].kind,
            Some(schedule_query::CallingPointKind::Terminate)
        );
        assert!(stops[1].timetable.working_minute_arrival.is_some());

        sqlx::query("DELETE FROM stanox_crs WHERE tiploc LIKE 'TEST-JRN-%'")
            .execute(&pool)
            .await
            .ok();
        sqlx::query("DELETE FROM trains WHERE id = $1")
            .bind(trains_id)
            .execute(&pool)
            .await
            .ok();
    }

    /// DB2-14: the batched build gives every train exactly what
    /// `build_journey_stops` gives it alone (movement events land on their
    /// own train only), a train with nothing to build is `Ok(None)`, and a
    /// train whose stored calling points don't parse fails alone.
    #[tokio::test]
    #[ignore = "requires a live database; run with `DATABASE_URL=... cargo test -p api \
                build_journey_stops_batch_matches_the_per_train_build -- --ignored --test-threads=1`"]
    async fn build_journey_stops_batch_matches_the_per_train_build() {
        let pool = connect().await;
        let service_date: NaiveDate = "2026-09-08".parse().unwrap();
        let train = |uid: &'static str| {
            let pool = pool.clone();
            async move {
                crate::data::trains::find_or_create_train(&pool, uid, service_date)
                    .await
                    .expect("find_or_create_train")
            }
        };
        let (a, b, c, d) = (
            train("TEST-JRNB-A").await,
            train("TEST-JRNB-B").await,
            train("TEST-JRNB-C").await,
            train("TEST-JRNB-D").await,
        );
        queries::upsert_stanox_crs(
            &pool,
            &[
                ("TEST-JRNB-1", "ZBA", "TEST-JRNB-X"),
                ("TEST-JRNB-2", "ZBB", "TEST-JRNB-Y"),
            ]
            .map(|(stanox, crs, tiploc)| common::StanoxCrsRecord {
                stanox: stanox.to_string(),
                crs: crs.to_string(),
                tiploc: tiploc.to_string(),
                station_name: crs.to_string(),
                source_sequence: 1,
                change_time_minutes: None,
            }),
        )
        .await
        .expect("seed stanox_crs");
        let cp = |from: &str, to: &str| {
            serde_json::json!([
                {"tiploc": from, "kind": "Origin", "bookedArrival": null,
                 "bookedDeparture": "09:00:00", "isHalfMinuteArrival": false,
                 "isHalfMinuteDeparture": false},
                {"tiploc": to, "kind": "Terminate", "bookedArrival": "10:00:00",
                 "bookedDeparture": null, "isHalfMinuteArrival": false,
                 "isHalfMinuteDeparture": false}
            ])
        };
        let cp_a = cp("TEST-JRNB-X", "TEST-JRNB-Y");
        let cp_b = cp("TEST-JRNB-Y", "TEST-JRNB-X");
        let bad = serde_json::json!({"not": "a list"});

        // A departure event for train A only.
        let departed: DateTime<Utc> = "2026-09-08T08:03:00Z".parse().unwrap();
        crate::data::train_tracking::upsert_train_movement(
            &pool,
            a,
            &common::TrainMovementEventMessage {
                tracked_train_id: 0,
                resolved_train_uid: None,
                resolved_train_id: None,
                identity_date: None,
                dedup_key: "test-jrnb-a-dep".to_string(),
                msg_type: "0003".to_string(),
                event_type: Some("DEPARTURE".to_string()),
                loc_stanox: Some("TEST-JRNB-1".to_string()),
                loc_crs: Some("ZBA".to_string()),
                planned_timestamp: Some("2026-09-08T08:00:00Z".parse().unwrap()),
                gbtt_timestamp: None,
                actual_timestamp: Some(departed),
                variation_status: Some("LATE".to_string()),
                raw_body: serde_json::json!({}),
                status: "en_route".to_string(),
                last_reported_location: Some("ZBA".to_string()),
                last_event_type: Some("DEPARTURE".to_string()),
                delay_minutes: Some(3),
                next_calling_point: None,
                eta_next: None,
                eta_source: None,
                platform: None,
            },
        )
        .await
        .expect("seed movement");

        let request = |trains_id, uid, json| JourneyStopsRequest {
            trains_id,
            train_uid: uid,
            service_date,
            calling_points_json: json,
            current_delay_minutes: None,
            skipped_stations: &[],
            platform: None,
            planned_platform: None,
            predicted_late_minutes: None,
        };
        let requests = [
            request(a, "TEST-JRNB-A", Some(&cp_a)),
            request(b, "TEST-JRNB-B", Some(&cp_b)),
            request(c, "TEST-JRNB-C", Some(&bad)),
            request(d, "TEST-JRNB-D", None),
        ];
        let batch = build_journey_stops_batch(&pool, &requests)
            .await
            .expect("shared reads succeed");
        assert_eq!(batch.len(), 4);

        for (index, json) in [(0, &cp_a), (1, &cp_b)] {
            let alone = build_journey_stops(
                &pool,
                requests[index].trains_id,
                requests[index].train_uid,
                service_date,
                Some(json),
                None,
                &[],
                None,
                None,
                None,
            )
            .await
            .expect("single build")
            .expect("stops");
            let batched = batch[index]
                .as_ref()
                .expect("no per-train error")
                .as_ref()
                .expect("stops");
            assert_eq!(
                serde_json::to_value(batched).unwrap(),
                serde_json::to_value(&alone).unwrap(),
                "train {index}"
            );
        }
        let a_stops = batch[0].as_ref().unwrap().as_ref().unwrap();
        assert_eq!(a_stops[0].actual_departure, Some(departed), "A's own event");
        let b_stops = batch[1].as_ref().unwrap().as_ref().unwrap();
        assert!(
            b_stops.iter().all(|stop| stop.actual_departure.is_none()),
            "A's event must not land on B"
        );
        assert!(
            batch[2].is_err(),
            "unparseable calling points fail that train only"
        );
        assert!(
            matches!(batch[3], Ok(None)),
            "no calling points and no fallback"
        );

        sqlx::query("DELETE FROM stanox_crs WHERE tiploc LIKE 'TEST-JRNB-%'")
            .execute(&pool)
            .await
            .ok();
        sqlx::query("DELETE FROM trains WHERE id = ANY($1)")
            .bind(vec![a, b, c, d])
            .execute(&pool)
            .await
            .ok();
    }

    /// End-to-end (real Postgres) proof of the board-and-platform overlay
    /// (`stop_board::apply_station_sample_board`) through
    /// `build_journey_stops`, with the train's RSID read from
    /// `schedule_destination_departures`:
    ///
    /// - the origin gets ITS row's platform although another train to the
    ///   same destination sits exactly on the booked time (the old
    ///   nearest-time overlay picked that one);
    /// - a sub-CRS intermediate stop (its own CRS has no board) gets its
    ///   platform from the main station's board through
    ///   `station_samples.tiplocs`;
    /// - a stop whose own row is cancelled still gets that row's platform,
    ///   with `platformStatus` `cancelled`;
    /// - the terminating stop (on no departure board) stays `None`.
    ///
    /// Times are relative to now: boards older than 10 minutes are ignored.
    /// So a stop can fall either side of London midnight, and its
    /// `dayOffset` is its ARRIVAL's day, as the schedule stores it (R-043):
    /// a stop booked to arrive 23:59 and depart 00:00 has offset 0, and its
    /// departure is dated to the next day from the pair. Taking the offset
    /// from the departure instead dated that departure a day too late, so
    /// the test failed whenever it ran at 23:10 or 23:20 London.
    #[tokio::test]
    #[ignore = "requires a live database; run with `DATABASE_URL=... cargo test -p api \
                build_journey_stops_attaches_each_calling_points_own_board_platform \
                -- --ignored --test-threads=1`"]
    async fn build_journey_stops_attaches_each_calling_points_own_board_platform() {
        use chrono::Timelike;
        let pool = connect().await;
        let polled_at = Utc::now();
        // The sums are on instants, read in London afterwards, so a clock
        // change inside the half hour moves the local times with it.
        let minute = |at: DateTime<Utc>| at.with_second(0).unwrap().with_nanosecond(0).unwrap();
        let origin_at = minute(polled_at + Duration::minutes(20));
        let intermediate_at = origin_at + Duration::minutes(10);
        let cancelled_at = origin_at + Duration::minutes(20);
        let terminus_at = origin_at + Duration::minutes(30);
        let service_date = common::zone::london_date(origin_at);
        let hhmm = |at: &DateTime<Utc>| common::zone::london_local(*at).format("%H:%M").to_string();
        let hhmmss = |at: &DateTime<Utc>| {
            common::zone::london_local(*at)
                .format("%H:%M:%S")
                .to_string()
        };
        let day_offset =
            |at: &DateTime<Utc>| (common::zone::london_date(*at) - service_date).num_days();
        let intermediate_arrival = intermediate_at - Duration::minutes(1);
        let cancelled_arrival = cancelled_at - Duration::minutes(1);

        // Before seeding and again on drop, pass or fail: a failure must not
        // leave its `schedule_destination_departures` row (a real date)
        // behind, which widens `GET /trains/search`'s published range for
        // every later test.
        let _cleanup = crate::test_support::FixtureCleanup::new(
            &pool,
            [
                "DELETE FROM station_samples WHERE crs IN ('ZPA', 'ZPB', 'ZPD')",
                "DELETE FROM stanox_crs WHERE tiploc IN ('ZTJPA', 'ZTJPBX', 'ZTJPC', 'ZTJPD')",
                "DELETE FROM schedule_destination_departures WHERE train_uid = 'TSTJPLT'",
                "DELETE FROM trains WHERE train_uid = 'TSTJPLT'",
            ],
        )
        .await;

        let trains_id = crate::data::trains::find_or_create_train(&pool, "TSTJPLT", service_date)
            .await
            .expect("find_or_create_train");
        sqlx::query(
            "INSERT INTO schedule_destination_departures \
             (service_date, destination_crs, scheduled, train_uid, origin_crs, operator_atoc, rsid) \
             VALUES ($1, 'ZPC', $2, 'TSTJPLT', 'ZPA', 'SW', 'SW123400') ON CONFLICT DO NOTHING",
        )
        .bind(service_date)
        .bind(common::zone::london_time(origin_at))
        .execute(&pool)
        .await
        .expect("seed schedule_destination_departures");

        // ZTJPBX is a sub-CRS TIPLOC (CRS ZPX, no board of its own) that
        // ZPB's board covers.
        let records: Vec<common::StanoxCrsRecord> = [
            ("TEST-JRNP-1", "ZPA", "ZTJPA"),
            ("TEST-JRNP-2", "ZPX", "ZTJPBX"),
            ("TEST-JRNP-3", "ZPC", "ZTJPC"),
            ("TEST-JRNP-4", "ZPD", "ZTJPD"),
        ]
        .into_iter()
        .map(|(stanox, crs, tiploc)| common::StanoxCrsRecord {
            stanox: stanox.to_string(),
            crs: crs.to_string(),
            tiploc: tiploc.to_string(),
            station_name: crs.to_string(),
            source_sequence: 1,
            change_time_minutes: None,
        })
        .collect();
        queries::upsert_stanox_crs(&pool, &records)
            .await
            .expect("seed stanox_crs");

        let row =
            |service_id: &str, scheduled: String, rsid: &str, platform: &str, planned: &str| {
                serde_json::json!({
                    "service_id": service_id, "operator": "SW", "destination_crs": "ZPC",
                    "scheduled": scheduled, "estimated": "On time", "is_cancelled": false,
                    "delay_minutes": 0, "skipped_stations": [], "rsid": rsid,
                    "platform": platform, "planned_platform": planned
                })
            };
        let mut cancelled = row("9100001ZTJPD__1", hhmm(&cancelled_at), "SW123400", "5", "5");
        cancelled["is_cancelled"] = serde_json::json!(true);
        cancelled["estimated"] = serde_json::json!("Cancelled");
        for (crs, tiplocs, departures) in [
            (
                "ZPA",
                vec!["ZTJPA"],
                serde_json::json!([
                    // Another train, same destination, exactly on the booked time.
                    row("9100002ZTJPA__1", hhmm(&origin_at), "SW999900", "1", "1"),
                    row(
                        "9100001ZTJPA__1",
                        hhmm(&(origin_at + Duration::minutes(1))),
                        "SW123400",
                        "9",
                        "6",
                    ),
                ]),
            ),
            (
                "ZPB",
                vec!["ZTJPB", "ZTJPBX"],
                serde_json::json!([row(
                    "9100001ZTJPBX_1",
                    hhmm(&intermediate_at),
                    "SW123400",
                    "2",
                    "2"
                )]),
            ),
            ("ZPD", vec!["ZTJPD"], serde_json::json!([cancelled])),
        ] {
            sqlx::query(
                "INSERT INTO station_samples (crs, polled_at, departures, tiplocs) \
                 VALUES ($1, $2, $3, $4) \
                 ON CONFLICT (crs) DO UPDATE SET polled_at = EXCLUDED.polled_at, \
                 departures = EXCLUDED.departures, tiplocs = EXCLUDED.tiplocs",
            )
            .bind(crs)
            .bind(polled_at)
            .bind(departures)
            .bind(tiplocs)
            .execute(&pool)
            .await
            .expect("seed station_samples");
        }

        let calling_points = serde_json::json!([
            { "tiploc": "ZTJPA", "kind": "Origin", "dayOffset": 0,
              "bookedArrival": null, "bookedDeparture": hhmmss(&origin_at), "platform": "6" },
            { "tiploc": "ZTJPBX", "kind": "Intermediate",
              "dayOffset": day_offset(&intermediate_arrival),
              "bookedArrival": hhmmss(&intermediate_arrival),
              "bookedDeparture": hhmmss(&intermediate_at) },
            { "tiploc": "ZTJPD", "kind": "Intermediate",
              "dayOffset": day_offset(&cancelled_arrival),
              "bookedArrival": hhmmss(&cancelled_arrival),
              "bookedDeparture": hhmmss(&cancelled_at) },
            { "tiploc": "ZTJPC", "kind": "Terminate", "dayOffset": day_offset(&terminus_at),
              "bookedArrival": hhmmss(&terminus_at), "bookedDeparture": null }
        ]);

        let stops = build_journey_stops(
            &pool,
            trains_id,
            "TSTJPLT",
            service_date,
            Some(&calling_points),
            None,
            &[],
            None,
            None,
            None,
        )
        .await
        .expect("build_journey_stops")
        .expect("Some stops from calling_points_json");

        assert_eq!(
            stops[0].platform.as_deref(),
            Some("9"),
            "our row, not the nearest"
        );
        assert_eq!(stops[0].planned_platform.as_deref(), Some("6"));
        assert!(stops[0].platform_changed);
        assert!(stops[0].board.is_some());
        assert_eq!(stops[1].crs.as_deref(), Some("ZPX"));
        assert_eq!(
            stops[1].platform.as_deref(),
            Some("2"),
            "sub-CRS via tiplocs"
        );
        assert_eq!(stops[1].planned_platform.as_deref(), Some("2"));
        assert!(!stops[1].platform_changed);
        assert_eq!(stops[1].platform_status, Some(PlatformStatus::Active));
        assert_eq!(stops[2].platform.as_deref(), Some("5"), "cancelled row");
        assert_eq!(stops[2].platform_status, Some(PlatformStatus::Cancelled));
        assert!(stops[2].board.as_ref().unwrap().is_cancelled);
        assert_eq!(stops[3].platform, None);
        assert_eq!(stops[3].planned_platform, None);
        assert_eq!(stops[3].platform_status, None);
        // CIF booked platform off `trains.calling_points`: present where the
        // stored JSON carries one, `None` where it doesn't (an older row).
        assert_eq!(stops[0].booked_platform.as_deref(), Some("6"));
        assert_eq!(stops[1].booked_platform, None);
        assert_eq!(stops[3].booked_platform, None);
    }

    /// End-to-end (real Postgres) counterpart to the pure
    /// `every_short_padded_tiploc_on_the_real_kingston_loop_journey_resolves_to_its_crs`
    /// unit test:
    /// proves the whole `crs_for_tiplocs_batch` round-trip -- the
    /// `normalize_code`d lookup against the stored (normalised) TIPLOC AND
    /// `tiploc_key` on the Rust side -- resolves a real, sub-7-character, space-padded schedule
    /// TIPLOC. The stored `stanox_crs.tiploc` is written UNPADDED here
    /// because that is exactly what `schedule-reference`'s `parse_ti_lines`
    /// (`line[2..9].trim()`) writes, which is the whole asymmetry the live
    /// bug came from.
    #[tokio::test]
    #[ignore = "requires a live database; run with `DATABASE_URL=... cargo test -p api \
                build_journey_stops_resolves_a_space_padded_sub_seven_char_tiploc \
                -- --ignored --test-threads=1`"]
    async fn build_journey_stops_resolves_a_space_padded_sub_seven_char_tiploc() {
        let pool = connect().await;
        let service_date: NaiveDate = "2026-09-14".parse().unwrap();
        let trains_id =
            crate::data::trains::find_or_create_train(&pool, "TEST-JRN-PAD", service_date)
                .await
                .expect("find_or_create_train");

        sqlx::query("DELETE FROM stanox_crs WHERE stanox LIKE 'TEST-JRN-PAD-%'")
            .execute(&pool)
            .await
            .ok();

        queries::upsert_stanox_crs(
            &pool,
            &[
                common::StanoxCrsRecord {
                    stanox: "TEST-JRN-PAD-1".to_string(),
                    crs: "WAT".to_string(),
                    // Exactly 7 characters -- resolved even before the fix.
                    tiploc: "WATRLMN".to_string(),
                    station_name: "LONDON WATERLOO".to_string(),
                    source_sequence: 1,
                    change_time_minutes: None,
                },
                common::StanoxCrsRecord {
                    stanox: "TEST-JRN-PAD-2".to_string(),
                    crs: "PUT".to_string(),
                    // 6 characters, stored trimmed exactly as
                    // `parse_ti_lines` writes it -- the failing case.
                    tiploc: "PUTNEY".to_string(),
                    station_name: "PUTNEY".to_string(),
                    source_sequence: 1,
                    change_time_minutes: None,
                },
            ],
        )
        .await
        .expect("seed stanox_crs");

        // TIPLOCs exactly as the CIF schedule body carries them and as
        // `ScheduleCallingPointDto` stores them: the fixed 7-character,
        // space-padded field.
        let calling_points = serde_json::json!([
            {
                "tiploc": "WATRLMN",
                "kind": "Origin",
                "bookedArrival": null,
                "bookedDeparture": "07:27:00",
                "isHalfMinuteArrival": false,
                "isHalfMinuteDeparture": false
            },
            {
                "tiploc": "PUTNEY ",
                "kind": "Terminate",
                "bookedArrival": "08:26:00",
                "bookedDeparture": null,
                "isHalfMinuteArrival": false,
                "isHalfMinuteDeparture": false
            }
        ]);

        let stops = build_journey_stops(
            &pool,
            trains_id,
            "TEST-JRN-PAD",
            service_date,
            Some(&calling_points),
            None,
            &[],
            None,
            None,
            None,
        )
        .await
        .expect("build_journey_stops")
        .expect("Some stops from calling_points_json");

        assert_eq!(stops.len(), 2);
        assert_eq!(stops[0].crs.as_deref(), Some("WAT"));
        assert_eq!(
            stops[1].crs.as_deref(),
            Some("PUT"),
            "a space-padded 6-character TIPLOC must resolve against its trimmed \
             stanox_crs row; before this fix it came back None and the page rendered \
             \"Unknown location\""
        );
        assert_eq!(
            stops[1].tiploc.as_deref(),
            Some("PUTNEY"),
            "the emitted wire tiploc must be the bare code, not the padded field"
        );

        sqlx::query("DELETE FROM stanox_crs WHERE stanox LIKE 'TEST-JRN-PAD-%'")
            .execute(&pool)
            .await
            .ok();
        sqlx::query("DELETE FROM trains WHERE id = $1")
            .bind(trains_id)
            .execute(&pool)
            .await
            .ok();
    }

    /// Seeds `stanox_crs` for a fallback-source test's calling points (real
    /// TIPLOC->CRS resolution is now part of this path -- see
    /// `queries::list_schedule_calling_points_full_for_train`'s own doc
    /// comment) and returns the same pool so callers can chain further
    /// setup. TIPLOCs are just the given CRS prefixed with `tiploc_prefix`
    /// so each test's own fixture rows stay visually paired with their
    /// resolved CRS.
    async fn seed_fallback_stanox_crs(pool: &PgPool, tiploc_prefix: &str, crs_codes: &[&str]) {
        let records: Vec<common::StanoxCrsRecord> = crs_codes
            .iter()
            .enumerate()
            .map(|(i, crs)| common::StanoxCrsRecord {
                stanox: format!("{tiploc_prefix}-{i}"),
                crs: (*crs).to_string(),
                tiploc: format!("{tiploc_prefix}-{crs}"),
                station_name: (*crs).to_string(),
                source_sequence: 1,
                change_time_minutes: None,
            })
            .collect();
        queries::upsert_stanox_crs(pool, &records)
            .await
            .expect("seed stanox_crs for fallback source test");
    }

    /// The public times, exact working times and direction stored on
    /// `schedule_calling_points_full` reach the stop, and the planner's
    /// whole-day read sees the direction flags.
    #[tokio::test]
    #[ignore = "requires a live database; run with `DATABASE_URL=... cargo test -p api \
                schedule_calling_points_full_public_times_and_direction_reach_the_stop \
                -- --ignored --test-threads=1`"]
    async fn schedule_calling_points_full_public_times_and_direction_reach_the_stop() {
        let pool = connect().await;
        let service_date: NaiveDate = "2026-10-01".parse().unwrap();
        let trains_id =
            crate::data::trains::find_or_create_train(&pool, "TEST-JRN-PUB", service_date)
                .await
                .expect("find_or_create_train");
        sqlx::query("DELETE FROM schedule_calling_points_full WHERE uid = 'TEST-JRN-PUB'")
            .execute(&pool)
            .await
            .ok();
        let time = |s: &str| Some(s.parse::<chrono::NaiveTime>().unwrap());
        let row = |seq: i16, tiploc: &str, kind: &str| queries::ScheduleCallingPointsFullRow {
            service_date,
            uid: "TEST-JRN-PUB".to_string(),
            seq,
            tiploc: tiploc.to_string(),
            kind: kind.to_string(),
            ..Default::default()
        };
        queries::upsert_schedule_calling_points_full(
            &pool,
            &[
                queries::ScheduleCallingPointsFullRow {
                    booked_departure: time("15:59:00"),
                    working_departure: time("15:59:30"),
                    public_departure: time("15:59:00"),
                    can_board: Some(true),
                    can_alight: Some(false),
                    request_stop: Some(false),
                    ..row(0, "TEST-JRN-PUB-CAR", "origin")
                },
                queries::ScheduleCallingPointsFullRow {
                    working_pass: time("16:30:30"),
                    can_board: Some(false),
                    can_alight: Some(false),
                    request_stop: Some(false),
                    ..row(1, "TEST-JRN-PUB-JN", "intermediate")
                },
                queries::ScheduleCallingPointsFullRow {
                    booked_arrival: time("17:00:00"),
                    booked_departure: time("17:02:00"),
                    working_arrival: time("17:00:30"),
                    working_departure: time("17:02:00"),
                    public_arrival: time("17:01:00"),
                    can_board: Some(false),
                    can_alight: Some(true),
                    request_stop: Some(false),
                    ..row(2, "TEST-JRN-PUB-MTH", "intermediate")
                },
                queries::ScheduleCallingPointsFullRow {
                    booked_arrival: time("17:21:00"),
                    working_arrival: time("17:21:00"),
                    public_arrival: time("17:21:00"),
                    can_board: Some(false),
                    can_alight: Some(true),
                    request_stop: Some(false),
                    ..row(3, "TEST-JRN-PUB-GLC", "terminate")
                },
            ],
        )
        .await
        .expect("seed schedule_calling_points_full");

        let stops = build_journey_stops(
            &pool,
            trains_id,
            "TEST-JRN-PUB",
            service_date,
            None,
            None,
            &[],
            None,
            None,
            None,
        )
        .await
        .expect("build_journey_stops")
        .expect("stops");
        let at = |s: &str| Some(s.parse::<DateTime<Utc>>().unwrap());
        assert_eq!(stops.len(), 4);
        assert_eq!(stops[1].timetable.working_pass, at("2026-10-01T15:30:30Z"));
        assert!(stops[1].timetable.passing_point && !stops[2].timetable.passing_point);
        let motherwell = &stops[2].timetable;
        assert_eq!(motherwell.public_arrival, at("2026-10-01T16:01:00Z"));
        assert_eq!(motherwell.public_departure, None);
        assert_eq!(motherwell.working_arrival, at("2026-10-01T16:00:30Z"));
        assert!(!motherwell.can_board && motherwell.can_alight);

        let by_uid = crate::data::trip_planning::fetch_calling_points_for_date(&pool, service_date)
            .await
            .expect("fetch")
            .expect("rows for the date");
        let points = &by_uid["TEST-JRN-PUB"];
        assert!(points[0].can_board && !points[0].can_alight);
        assert!(!points[2].can_board && points[2].can_alight);

        sqlx::query("DELETE FROM schedule_calling_points_full WHERE uid = 'TEST-JRN-PUB'")
            .execute(&pool)
            .await
            .ok();
    }

    #[tokio::test]
    #[ignore = "requires a live database; run with `DATABASE_URL=... cargo test -p api \
                build_journey_stops_falls_back_to_schedule_calling_points_full \
                -- --ignored --test-threads=1`"]
    async fn build_journey_stops_falls_back_to_schedule_calling_points_full() {
        let pool = connect().await;
        let service_date: NaiveDate = "2026-09-08".parse().unwrap();
        let trains_id =
            crate::data::trains::find_or_create_train(&pool, "TEST-JRN-FB", service_date)
                .await
                .expect("find_or_create_train");
        sqlx::query("DELETE FROM schedule_calling_points_full WHERE uid = 'TEST-JRN-FB'")
            .execute(&pool)
            .await
            .ok();
        seed_fallback_stanox_crs(&pool, "TEST-JRN-FB", &["RDG", "SLO", "WAT"]).await;

        queries::upsert_schedule_calling_points_full(
            &pool,
            &[
                queries::ScheduleCallingPointsFullRow {
                    service_date,
                    uid: "TEST-JRN-FB".to_string(),
                    seq: 0,
                    tiploc: "TEST-JRN-FB-RDG".to_string(),
                    kind: "origin".to_string(),
                    booked_arrival: None,
                    booked_departure: Some("08:00:00".parse().unwrap()),
                    day_offset: 0,
                    platform: Some("4".to_string()),
                    ..Default::default()
                },
                queries::ScheduleCallingPointsFullRow {
                    service_date,
                    uid: "TEST-JRN-FB".to_string(),
                    seq: 1,
                    tiploc: "TEST-JRN-FB-SLO".to_string(),
                    kind: "intermediate".to_string(),
                    booked_arrival: Some("08:19:00".parse().unwrap()),
                    booked_departure: Some("08:20:00".parse().unwrap()),
                    day_offset: 0,
                    platform: None,
                    ..Default::default()
                },
                queries::ScheduleCallingPointsFullRow {
                    service_date,
                    uid: "TEST-JRN-FB".to_string(),
                    seq: 2,
                    tiploc: "TEST-JRN-FB-WAT".to_string(),
                    kind: "terminate".to_string(),
                    booked_arrival: None,
                    booked_departure: None,
                    day_offset: 0,
                    platform: Some("12".to_string()),
                    ..Default::default()
                },
            ],
        )
        .await
        .expect("seed schedule_calling_points_full");

        let stops = build_journey_stops(
            &pool,
            trains_id,
            "TEST-JRN-FB",
            service_date,
            None,
            None,
            &[],
            None,
            None,
            None,
        )
        .await
        .expect("build_journey_stops")
        .expect("Some stops from the fallback source");

        assert_eq!(
            stops.len(),
            3,
            "RDG + SLO + WAT terminus, straight off the schedule's own rows"
        );
        assert_eq!(stops[0].crs.as_deref(), Some("RDG"));
        assert_eq!(
            stops[0].kind,
            Some(schedule_query::CallingPointKind::Origin)
        );
        assert_eq!(stops[1].crs.as_deref(), Some("SLO"));
        assert_eq!(
            stops[1].kind,
            Some(schedule_query::CallingPointKind::Intermediate)
        );
        assert_eq!(stops[2].crs.as_deref(), Some("WAT"));
        assert_eq!(
            stops[2].kind,
            Some(schedule_query::CallingPointKind::Terminate)
        );
        assert!(
            stops[2].timetable.working_minute_arrival.is_none(),
            "no arrival time known from this source yet"
        );
        // CIF booked platform, straight off `schedule_calling_points_full.platform`
        // -- a blank CIF field (the SLO row) stays `None`, and none of it
        // leaks into the separate Darwin `platform`/`planned_platform` pair.
        assert_eq!(stops[0].booked_platform.as_deref(), Some("4"));
        assert_eq!(stops[1].booked_platform, None);
        assert_eq!(stops[2].booked_platform.as_deref(), Some("12"));
        assert!(stops.iter().all(|stop| stop.platform.is_none()
            && stop.planned_platform.is_none()
            && !stop.platform_changed));

        sqlx::query("DELETE FROM schedule_calling_points_full WHERE uid = 'TEST-JRN-FB'")
            .execute(&pool)
            .await
            .ok();
        sqlx::query("DELETE FROM stanox_crs WHERE tiploc LIKE 'TEST-JRN-FB-%'")
            .execute(&pool)
            .await
            .ok();
        sqlx::query("DELETE FROM trains WHERE id = $1")
            .bind(trains_id)
            .execute(&pool)
            .await
            .ok();
    }

    #[tokio::test]
    #[ignore = "requires a live database; run with `DATABASE_URL=... cargo test -p api \
                build_journey_stops_fallback_terminus_uses_the_schedules_own_destination_arrival \
                -- --ignored --test-threads=1`"]
    async fn build_journey_stops_fallback_terminus_uses_the_schedules_own_destination_arrival() {
        // 2026-09-22 UX review finding I16/2.7 ("the terminus row has no
        // times at all"): the terminating stop this fallback source
        // produces must carry the schedule's own booked terminus arrival,
        // not a blank cell, whenever the real schedule has one. This is the
        // companion to the test immediately above (which covers the
        // genuinely-`None` case unchanged): here `booked_arrival` on the
        // `terminate` row IS populated, and the resulting stop must pick it
        // up.
        let pool = connect().await;
        let service_date: NaiveDate = "2026-09-08".parse().unwrap();
        let trains_id =
            crate::data::trains::find_or_create_train(&pool, "TEST-JRN-FBA", service_date)
                .await
                .expect("find_or_create_train");
        sqlx::query("DELETE FROM schedule_calling_points_full WHERE uid = 'TEST-JRN-FBA'")
            .execute(&pool)
            .await
            .ok();
        seed_fallback_stanox_crs(&pool, "TEST-JRN-FBA", &["RDG", "SLO", "WAT"]).await;

        queries::upsert_schedule_calling_points_full(
            &pool,
            &[
                queries::ScheduleCallingPointsFullRow {
                    service_date,
                    uid: "TEST-JRN-FBA".to_string(),
                    seq: 0,
                    tiploc: "TEST-JRN-FBA-RDG".to_string(),
                    kind: "origin".to_string(),
                    booked_arrival: None,
                    booked_departure: Some("08:00:00".parse().unwrap()),
                    day_offset: 0,
                    platform: None,
                    ..Default::default()
                },
                queries::ScheduleCallingPointsFullRow {
                    service_date,
                    uid: "TEST-JRN-FBA".to_string(),
                    seq: 1,
                    tiploc: "TEST-JRN-FBA-SLO".to_string(),
                    kind: "intermediate".to_string(),
                    booked_arrival: Some("08:19:00".parse().unwrap()),
                    booked_departure: Some("08:20:00".parse().unwrap()),
                    day_offset: 0,
                    platform: None,
                    ..Default::default()
                },
                queries::ScheduleCallingPointsFullRow {
                    service_date,
                    uid: "TEST-JRN-FBA".to_string(),
                    seq: 2,
                    tiploc: "TEST-JRN-FBA-WAT".to_string(),
                    kind: "terminate".to_string(),
                    booked_arrival: Some("09:15:00".parse().unwrap()),
                    booked_departure: None,
                    day_offset: 0,
                    platform: None,
                    ..Default::default()
                },
            ],
        )
        .await
        .expect("seed schedule_calling_points_full");

        let stops = build_journey_stops(
            &pool,
            trains_id,
            "TEST-JRN-FBA",
            service_date,
            None,
            None,
            &[],
            None,
            None,
            None,
        )
        .await
        .expect("build_journey_stops")
        .expect("Some stops from the fallback source");

        assert_eq!(stops.len(), 3, "RDG + SLO + WAT terminus");
        assert_eq!(stops[2].crs.as_deref(), Some("WAT"));
        assert_eq!(
            stops[2].kind,
            Some(schedule_query::CallingPointKind::Terminate)
        );
        assert_eq!(
            stops[2].timetable.working_minute_arrival,
            london_to_utc(service_date.and_time("09:15:00".parse().unwrap())),
            "the terminus row's own booked arrival, not a blank cell"
        );

        sqlx::query("DELETE FROM schedule_calling_points_full WHERE uid = 'TEST-JRN-FBA'")
            .execute(&pool)
            .await
            .ok();
        sqlx::query("DELETE FROM stanox_crs WHERE tiploc LIKE 'TEST-JRN-FBA-%'")
            .execute(&pool)
            .await
            .ok();
        sqlx::query("DELETE FROM trains WHERE id = $1")
            .bind(trains_id)
            .execute(&pool)
            .await
            .ok();
    }

    #[tokio::test]
    #[ignore = "requires a live database; run with `DATABASE_URL=... cargo test -p api \
                build_journey_stops_returns_none_when_neither_source_has_anything \
                -- --ignored --test-threads=1`"]
    async fn build_journey_stops_returns_none_when_neither_source_has_anything() {
        let pool = connect().await;
        let service_date: NaiveDate = "2026-09-08".parse().unwrap();
        let trains_id =
            crate::data::trains::find_or_create_train(&pool, "TEST-JRN-NONE", service_date)
                .await
                .expect("find_or_create_train");
        sqlx::query("DELETE FROM schedule_calling_points_full WHERE uid = 'TEST-JRN-NONE'")
            .execute(&pool)
            .await
            .ok();

        let stops = build_journey_stops(
            &pool,
            trains_id,
            "TEST-JRN-NONE",
            service_date,
            None,
            None,
            &[],
            None,
            None,
            None,
        )
        .await
        .expect("build_journey_stops");

        assert!(stops.is_none());

        sqlx::query("DELETE FROM trains WHERE id = $1")
            .bind(trains_id)
            .execute(&pool)
            .await
            .ok();
    }

    #[tokio::test]
    #[ignore = "requires a live database; run with `DATABASE_URL=... cargo test -p api \
                build_journey_stops_overlays_a_departure_event_with_correct_delay_sign \
                -- --ignored --test-threads=1`"]
    async fn build_journey_stops_overlays_a_departure_event_with_correct_delay_sign() {
        let pool = connect().await;
        let service_date: NaiveDate = "2026-09-08".parse().unwrap();
        let trains_id =
            crate::data::trains::find_or_create_train(&pool, "TEST-JRN-OV", service_date)
                .await
                .expect("find_or_create_train");
        sqlx::query("DELETE FROM schedule_calling_points_full WHERE uid = 'TEST-JRN-OV'")
            .execute(&pool)
            .await
            .ok();
        seed_fallback_stanox_crs(&pool, "TEST-JRN-OV", &["RDG", "WAT"]).await;

        queries::upsert_schedule_calling_points_full(
            &pool,
            &[
                queries::ScheduleCallingPointsFullRow {
                    service_date,
                    uid: "TEST-JRN-OV".to_string(),
                    seq: 0,
                    tiploc: "TEST-JRN-OV-RDG".to_string(),
                    kind: "origin".to_string(),
                    booked_arrival: None,
                    booked_departure: Some("08:00:00".parse().unwrap()),
                    day_offset: 0,
                    platform: None,
                    ..Default::default()
                },
                queries::ScheduleCallingPointsFullRow {
                    service_date,
                    uid: "TEST-JRN-OV".to_string(),
                    seq: 1,
                    tiploc: "TEST-JRN-OV-WAT".to_string(),
                    kind: "terminate".to_string(),
                    booked_arrival: None,
                    booked_departure: None,
                    day_offset: 0,
                    platform: None,
                    ..Default::default()
                },
            ],
        )
        .await
        .expect("seed schedule_calling_points_full");

        sqlx::query("DELETE FROM train_movement_events WHERE trains_id = $1")
            .bind(trains_id)
            .execute(&pool)
            .await
            .ok();

        sqlx::query(
            "INSERT INTO train_movement_events \
                (trains_id, dedup_key, msg_type, event_type, loc_crs, planned_timestamp, \
                 actual_timestamp, variation_status, raw_body) \
             VALUES ($1, 'k1', '0003', 'DEPARTURE', 'RDG', '2026-09-08T07:00:00Z', \
                     '2026-09-08T07:04:00Z', 'LATE', '{}'::jsonb)",
        )
        .bind(trains_id)
        .execute(&pool)
        .await
        .expect("seed train_movement_events");

        let stops = build_journey_stops(
            &pool,
            trains_id,
            "TEST-JRN-OV",
            service_date,
            None,
            None,
            &[],
            None,
            None,
            None,
        )
        .await
        .expect("build_journey_stops")
        .expect("Some stops");

        assert_eq!(stops.len(), 2, "RDG + WAT terminus");
        assert_eq!(stops[0].crs.as_deref(), Some("RDG"));
        assert_eq!(
            stops[0].actual_departure,
            "2026-09-08T07:04:00Z".parse().ok()
        );
        assert_eq!(stops[0].last_event_type.as_deref(), Some("DEPARTURE"));
        assert_eq!(
            stops[0].delay_minutes,
            Some(4),
            "actual 4 minutes after this event's own planned time"
        );
        assert_eq!(stops[1].crs.as_deref(), Some("WAT"));
        assert_eq!(
            stops[1].kind,
            Some(schedule_query::CallingPointKind::Terminate)
        );

        sqlx::query("DELETE FROM train_movement_events WHERE trains_id = $1")
            .bind(trains_id)
            .execute(&pool)
            .await
            .ok();
        sqlx::query("DELETE FROM schedule_calling_points_full WHERE uid = 'TEST-JRN-OV'")
            .execute(&pool)
            .await
            .ok();
        sqlx::query("DELETE FROM stanox_crs WHERE tiploc LIKE 'TEST-JRN-OV-%'")
            .execute(&pool)
            .await
            .ok();
        sqlx::query("DELETE FROM trains WHERE id = $1")
            .bind(trains_id)
            .execute(&pool)
            .await
            .ok();
    }

    /// Regression test for the final whole-branch review's Finding 2: a
    /// stop with BOTH a booked arrival (10:00 London) and a booked
    /// departure (10:02 London) -- a real Intermediate calling point with
    /// a dwell time -- gets an `ARRIVAL`-only movement event one minute
    /// LATE. Under the old, buggy code (`scheduled_reference =
    /// stop.timetable.working_minute_departure.or(stop.timetable.working_minute_arrival)`, unconditional
    /// "prefer departure"), this would have paired the actual ARRIVAL
    /// (09:01 UTC) against the booked DEPARTURE (09:02 UTC), computing
    /// `09:01 - 09:02 = -1 minute` (`Some(-1)`, rendering as "1m early"
    /// for a train that arrived late). The fix pairs by
    /// `last_event_type` instead, so this asserts `Some(1)` (correctly
    /// late), NOT `Some(-1)`.
    #[tokio::test]
    #[ignore = "requires a live database; run with `DATABASE_URL=... cargo test -p api \
                build_journey_stops_overlays_an_arrival_event_pairing_arrival_with_arrival_not_departure \
                -- --ignored --test-threads=1`"]
    async fn build_journey_stops_overlays_an_arrival_event_pairing_arrival_with_arrival_not_departure()
     {
        let pool = connect().await;
        let service_date: NaiveDate = "2026-09-08".parse().unwrap();
        let trains_id =
            crate::data::trains::find_or_create_train(&pool, "TEST-JRN-ARR", service_date)
                .await
                .expect("find_or_create_train");

        queries::upsert_stanox_crs(
            &pool,
            &[
                common::StanoxCrsRecord {
                    stanox: "TEST-JRN-ARR-1".to_string(),
                    crs: "PAD".to_string(),
                    tiploc: "TEST-JRN-ARR-ORIGIN".to_string(),
                    station_name: "PADDINGTON".to_string(),
                    source_sequence: 1,
                    change_time_minutes: None,
                },
                common::StanoxCrsRecord {
                    stanox: "TEST-JRN-ARR-2".to_string(),
                    crs: "TSA".to_string(),
                    tiploc: "TEST-JRN-ARR-MID".to_string(),
                    station_name: "TEST STATION A".to_string(),
                    source_sequence: 1,
                    change_time_minutes: None,
                },
            ],
        )
        .await
        .expect("seed stanox_crs");

        // Booked arrival 10:00 London, booked departure 10:02 London --
        // 2026-09-08 is within BST (UTC+1), so 09:00Z/09:02Z respectively.
        let calling_points = serde_json::json!([
            {
                "tiploc": "TEST-JRN-ARR-ORIGIN",
                "kind": "Origin",
                "bookedArrival": null,
                "bookedDeparture": "09:00:00",
                "isHalfMinuteArrival": false,
                "isHalfMinuteDeparture": false
            },
            {
                "tiploc": "TEST-JRN-ARR-MID",
                "kind": "Intermediate",
                "bookedArrival": "10:00:00",
                "bookedDeparture": "10:02:00",
                "isHalfMinuteArrival": false,
                "isHalfMinuteDeparture": false
            }
        ]);

        sqlx::query("DELETE FROM train_movement_events WHERE trains_id = $1")
            .bind(trains_id)
            .execute(&pool)
            .await
            .ok();

        sqlx::query(
            "INSERT INTO train_movement_events \
                (trains_id, dedup_key, msg_type, event_type, loc_crs, planned_timestamp, \
                 actual_timestamp, variation_status, raw_body) \
             VALUES ($1, 'k-arr-1', '0001', 'ARRIVAL', 'TSA', '2026-09-08T09:00:00Z', \
                     '2026-09-08T09:01:00Z', 'LATE', '{}'::jsonb)",
        )
        .bind(trains_id)
        .execute(&pool)
        .await
        .expect("seed train_movement_events");

        let stops = build_journey_stops(
            &pool,
            trains_id,
            "TEST-JRN-ARR",
            service_date,
            Some(&calling_points),
            None,
            &[],
            None,
            None,
            None,
        )
        .await
        .expect("build_journey_stops")
        .expect("Some stops from calling_points_json");

        assert_eq!(stops.len(), 2);
        assert_eq!(stops[1].crs.as_deref(), Some("TSA"));
        assert_eq!(stops[1].last_event_type.as_deref(), Some("ARRIVAL"));
        assert_eq!(stops[1].actual_arrival, "2026-09-08T09:01:00Z".parse().ok());
        assert_eq!(
            stops[1].delay_minutes,
            Some(1),
            "must pair actual ARRIVAL (09:01Z) against booked ARRIVAL (09:00Z) -> 1 minute late; \
             the old buggy code paired it against booked DEPARTURE (09:02Z) -> Some(-1), \
             falsely rendering as \"1m early\""
        );

        sqlx::query("DELETE FROM train_movement_events WHERE trains_id = $1")
            .bind(trains_id)
            .execute(&pool)
            .await
            .ok();
        sqlx::query("DELETE FROM stanox_crs WHERE tiploc LIKE 'TEST-JRN-ARR-%'")
            .execute(&pool)
            .await
            .ok();
        sqlx::query("DELETE FROM trains WHERE id = $1")
            .bind(trains_id)
            .execute(&pool)
            .await
            .ok();
    }

    /// §6(d): a `PASS` event sets both `actual_arrival` and
    /// `actual_departure` to the same instant (a passing train's arrival
    /// and departure are the same instant for display purposes), and
    /// `delay_minutes` is computed correctly against whichever scheduled
    /// time is available (the fallback source here only ever has
    /// `scheduled_departure`).
    #[tokio::test]
    #[ignore = "requires a live database; run with `DATABASE_URL=... cargo test -p api \
                build_journey_stops_overlays_a_pass_event_setting_both_actual_times \
                -- --ignored --test-threads=1`"]
    async fn build_journey_stops_overlays_a_pass_event_setting_both_actual_times() {
        let pool = connect().await;
        let service_date: NaiveDate = "2026-09-08".parse().unwrap();
        let trains_id =
            crate::data::trains::find_or_create_train(&pool, "TEST-JRN-PASS", service_date)
                .await
                .expect("find_or_create_train");
        sqlx::query("DELETE FROM schedule_calling_points_full WHERE uid = 'TEST-JRN-PASS'")
            .execute(&pool)
            .await
            .ok();
        seed_fallback_stanox_crs(&pool, "TEST-JRN-PASS", &["RDG", "WAT"]).await;

        queries::upsert_schedule_calling_points_full(
            &pool,
            &[
                queries::ScheduleCallingPointsFullRow {
                    service_date,
                    uid: "TEST-JRN-PASS".to_string(),
                    seq: 0,
                    tiploc: "TEST-JRN-PASS-RDG".to_string(),
                    kind: "origin".to_string(),
                    booked_arrival: None,
                    booked_departure: Some("08:00:00".parse().unwrap()),
                    day_offset: 0,
                    platform: None,
                    ..Default::default()
                },
                queries::ScheduleCallingPointsFullRow {
                    service_date,
                    uid: "TEST-JRN-PASS".to_string(),
                    seq: 1,
                    tiploc: "TEST-JRN-PASS-WAT".to_string(),
                    kind: "terminate".to_string(),
                    booked_arrival: None,
                    booked_departure: None,
                    day_offset: 0,
                    platform: None,
                    ..Default::default()
                },
            ],
        )
        .await
        .expect("seed schedule_calling_points_full");

        sqlx::query("DELETE FROM train_movement_events WHERE trains_id = $1")
            .bind(trains_id)
            .execute(&pool)
            .await
            .ok();

        sqlx::query(
            "INSERT INTO train_movement_events \
                (trains_id, dedup_key, msg_type, event_type, loc_crs, planned_timestamp, \
                 actual_timestamp, variation_status, raw_body) \
             VALUES ($1, 'k-pass-1', '0002', 'PASS', 'RDG', '2026-09-08T07:00:00Z', \
                     '2026-09-08T07:02:00Z', 'LATE', '{}'::jsonb)",
        )
        .bind(trains_id)
        .execute(&pool)
        .await
        .expect("seed train_movement_events");

        let stops = build_journey_stops(
            &pool,
            trains_id,
            "TEST-JRN-PASS",
            service_date,
            None,
            None,
            &[],
            None,
            None,
            None,
        )
        .await
        .expect("build_journey_stops")
        .expect("Some stops");

        assert_eq!(stops.len(), 2, "RDG + WAT terminus");
        assert_eq!(stops[0].crs.as_deref(), Some("RDG"));
        assert_eq!(stops[0].last_event_type.as_deref(), Some("PASS"));
        let expected_instant: Option<DateTime<Utc>> = "2026-09-08T07:02:00Z".parse().ok();
        assert_eq!(stops[0].actual_arrival, expected_instant);
        assert_eq!(stops[0].actual_departure, expected_instant);
        assert_eq!(
            stops[0].delay_minutes,
            Some(2),
            "actual 2 minutes after this event's own planned time, via scheduled_departure \
             (the only scheduled time this fallback source has)"
        );

        sqlx::query("DELETE FROM train_movement_events WHERE trains_id = $1")
            .bind(trains_id)
            .execute(&pool)
            .await
            .ok();
        sqlx::query("DELETE FROM schedule_calling_points_full WHERE uid = 'TEST-JRN-PASS'")
            .execute(&pool)
            .await
            .ok();
        sqlx::query("DELETE FROM stanox_crs WHERE tiploc LIKE 'TEST-JRN-PASS-%'")
            .execute(&pool)
            .await
            .ok();
        sqlx::query("DELETE FROM trains WHERE id = $1")
            .bind(trains_id)
            .execute(&pool)
            .await
            .ok();
    }

    /// §6(e): a movement event whose `loc_crs` matches NO stop in the base
    /// list is silently dropped -- no panic, no stray extra stop, and none
    /// of the real stops' `actual_*`/`delay_minutes` fields get corrupted
    /// by it.
    #[tokio::test]
    #[ignore = "requires a live database; run with `DATABASE_URL=... cargo test -p api \
                build_journey_stops_silently_drops_an_event_whose_loc_crs_matches_no_stop \
                -- --ignored --test-threads=1`"]
    async fn build_journey_stops_silently_drops_an_event_whose_loc_crs_matches_no_stop() {
        let pool = connect().await;
        let service_date: NaiveDate = "2026-09-08".parse().unwrap();
        let trains_id =
            crate::data::trains::find_or_create_train(&pool, "TEST-JRN-NOMATCH", service_date)
                .await
                .expect("find_or_create_train");
        sqlx::query("DELETE FROM schedule_calling_points_full WHERE uid = 'TEST-JRN-NOMATCH'")
            .execute(&pool)
            .await
            .ok();
        seed_fallback_stanox_crs(&pool, "TEST-JRN-NOMATCH", &["RDG", "WAT"]).await;

        queries::upsert_schedule_calling_points_full(
            &pool,
            &[
                queries::ScheduleCallingPointsFullRow {
                    service_date,
                    uid: "TEST-JRN-NOMATCH".to_string(),
                    seq: 0,
                    tiploc: "TEST-JRN-NOMATCH-RDG".to_string(),
                    kind: "origin".to_string(),
                    booked_arrival: None,
                    booked_departure: Some("08:00:00".parse().unwrap()),
                    day_offset: 0,
                    platform: None,
                    ..Default::default()
                },
                queries::ScheduleCallingPointsFullRow {
                    service_date,
                    uid: "TEST-JRN-NOMATCH".to_string(),
                    seq: 1,
                    tiploc: "TEST-JRN-NOMATCH-WAT".to_string(),
                    kind: "terminate".to_string(),
                    booked_arrival: None,
                    booked_departure: None,
                    day_offset: 0,
                    platform: None,
                    ..Default::default()
                },
            ],
        )
        .await
        .expect("seed schedule_calling_points_full");

        sqlx::query("DELETE FROM train_movement_events WHERE trains_id = $1")
            .bind(trains_id)
            .execute(&pool)
            .await
            .ok();

        // 'ZZZ' is not RDG (the base stop) nor WAT (the synthetic
        // terminus) -- an unscheduled diversion location, or a
        // STANOX->CRS translation that doesn't line up with either
        // source's own CRS.
        sqlx::query(
            "INSERT INTO train_movement_events \
                (trains_id, dedup_key, msg_type, event_type, loc_crs, planned_timestamp, \
                 actual_timestamp, variation_status, raw_body) \
             VALUES ($1, 'k-nomatch-1', '0001', 'ARRIVAL', 'ZZZ', '2026-09-08T09:00:00Z', \
                     '2026-09-08T09:05:00Z', 'LATE', '{}'::jsonb)",
        )
        .bind(trains_id)
        .execute(&pool)
        .await
        .expect("seed train_movement_events");

        let stops = build_journey_stops(
            &pool,
            trains_id,
            "TEST-JRN-NOMATCH",
            service_date,
            None,
            None,
            &[],
            None,
            None,
            None,
        )
        .await
        .expect("build_journey_stops")
        .expect("Some stops");

        assert_eq!(
            stops.len(),
            2,
            "RDG + WAT terminus, no stray 'ZZZ' stop appended"
        );
        assert_eq!(stops[0].crs.as_deref(), Some("RDG"));
        assert_eq!(stops[0].actual_arrival, None);
        assert_eq!(stops[0].actual_departure, None);
        assert_eq!(stops[0].last_event_type, None);
        assert_eq!(stops[0].delay_minutes, None);
        assert_eq!(stops[1].crs.as_deref(), Some("WAT"));
        assert_eq!(stops[1].actual_arrival, None);
        assert_eq!(stops[1].actual_departure, None);
        assert_eq!(stops[1].last_event_type, None);
        assert_eq!(stops[1].delay_minutes, None);

        sqlx::query("DELETE FROM train_movement_events WHERE trains_id = $1")
            .bind(trains_id)
            .execute(&pool)
            .await
            .ok();
        sqlx::query("DELETE FROM schedule_calling_points_full WHERE uid = 'TEST-JRN-NOMATCH'")
            .execute(&pool)
            .await
            .ok();
        sqlx::query("DELETE FROM stanox_crs WHERE tiploc LIKE 'TEST-JRN-NOMATCH-%'")
            .execute(&pool)
            .await
            .ok();
        sqlx::query("DELETE FROM trains WHERE id = $1")
            .bind(trains_id)
            .execute(&pool)
            .await
            .ok();
    }

    /// Regression test for the live journey-page bug (2026-09-10, trains
    /// `L78923`/`C34231`): the real TRUST `TRAIN_MVT_ALL_TOC` feed was
    /// delivering `planned_timestamp`/`actual_timestamp` epoch millis that
    /// were BOTH consistently ~1 hour ahead of true UTC (an upstream feed
    /// issue -- confirmed against `received_at` -- outside this codebase;
    /// nothing in `common::trust_timestamp::parse_trust_epoch_millis_pair`
    /// needed to change). Because the skew hits both of TRUST's own fields equally,
    /// diffing them against EACH OTHER (this test) cancels it out and
    /// yields the true delay, whereas diffing TRUST's `actual` against the
    /// CIF-schedule-derived `scheduled_arrival` (a completely separate,
    /// correctly-BST-converted pipeline that the skew never touched) mixes
    /// two independent bases and manufactures a bogus ~59 minute "late".
    #[tokio::test]
    #[ignore = "requires a live database; run with `DATABASE_URL=... cargo test -p api \
                build_journey_stops_delay_uses_events_own_planned_timestamp_not_cif_schedule \
                -- --ignored --test-threads=1`"]
    async fn build_journey_stops_delay_uses_events_own_planned_timestamp_not_cif_schedule() {
        let pool = connect().await;
        let service_date: NaiveDate = "2026-09-08".parse().unwrap();
        let trains_id =
            crate::data::trains::find_or_create_train(&pool, "TEST-JRN-SKEW", service_date)
                .await
                .expect("find_or_create_train");

        queries::upsert_stanox_crs(
            &pool,
            &[
                common::StanoxCrsRecord {
                    stanox: "TEST-JRN-SKEW-1".to_string(),
                    crs: "PAD".to_string(),
                    tiploc: "TEST-JRN-SKEW-ORIGIN".to_string(),
                    station_name: "PADDINGTON".to_string(),
                    source_sequence: 1,
                    change_time_minutes: None,
                },
                common::StanoxCrsRecord {
                    stanox: "TEST-JRN-SKEW-2".to_string(),
                    crs: "TSB".to_string(),
                    tiploc: "TEST-JRN-SKEW-MID".to_string(),
                    station_name: "TEST STATION B".to_string(),
                    source_sequence: 1,
                    change_time_minutes: None,
                },
            ],
        )
        .await
        .expect("seed stanox_crs");

        // CIF schedule (correctly BST-converted): booked arrival 11:23
        // London on 2026-09-08 (BST, UTC+1) -> 10:23:00Z.
        let calling_points = serde_json::json!([
            {
                "tiploc": "TEST-JRN-SKEW-ORIGIN",
                "kind": "Origin",
                "bookedArrival": null,
                "bookedDeparture": "09:00:00",
                "isHalfMinuteArrival": false,
                "isHalfMinuteDeparture": false
            },
            {
                "tiploc": "TEST-JRN-SKEW-MID",
                "kind": "Terminate",
                "bookedArrival": "11:23:00",
                "bookedDeparture": null,
                "isHalfMinuteArrival": false,
                "isHalfMinuteDeparture": false
            }
        ]);

        sqlx::query("DELETE FROM train_movement_events WHERE trains_id = $1")
            .bind(trains_id)
            .execute(&pool)
            .await
            .ok();

        // The live-investigated scenario: TRUST's own two fields on this
        // event (`planned_timestamp` and `actual_timestamp`) are BOTH ~1
        // hour ahead of true UTC, but only 1 minute apart from EACH OTHER
        // -- this train is genuinely running 1 minute early per TRUST's
        // own self-consistent numbers, even though neither TRUST
        // timestamp lines up at all with the correctly-converted CIF
        // schedule time (10:23:00Z).
        sqlx::query(
            "INSERT INTO train_movement_events \
                (trains_id, dedup_key, msg_type, event_type, loc_crs, planned_timestamp, \
                 actual_timestamp, variation_status, raw_body) \
             VALUES ($1, 'k-skew-1', '0001', 'ARRIVAL', 'TSB', '2026-09-08T11:23:00Z', \
                     '2026-09-08T11:22:00Z', 'EARLY', '{}'::jsonb)",
        )
        .bind(trains_id)
        .execute(&pool)
        .await
        .expect("seed train_movement_events");

        let stops = build_journey_stops(
            &pool,
            trains_id,
            "TEST-JRN-SKEW",
            service_date,
            Some(&calling_points),
            None,
            &[],
            None,
            None,
            None,
        )
        .await
        .expect("build_journey_stops")
        .expect("Some stops from calling_points_json");

        assert_eq!(stops.len(), 2);
        assert_eq!(stops[1].crs.as_deref(), Some("TSB"));
        assert_eq!(
            stops[1].timetable.working_minute_arrival,
            "2026-09-08T10:23:00Z".parse().ok(),
            "the DISPLAYED scheduled time is still the correctly-BST-converted CIF value \
             -- this fix only changes the delay-minutes arithmetic, not what's shown as \
             \"scheduled\""
        );
        assert_eq!(stops[1].actual_arrival, "2026-09-08T11:22:00Z".parse().ok());
        assert_eq!(
            stops[1].delay_minutes,
            Some(-1),
            "must diff TRUST's own actual_timestamp (11:22Z) against TRUST's own \
             planned_timestamp (11:23Z) on the SAME movement event row -> 1 minute early. \
             The old buggy code diffed TRUST's actual (11:22Z) against the CIF-derived \
             scheduled_arrival (10:23Z) instead -> Some(59), a bogus ~1 hour \"late\" caused \
             entirely by the upstream TRUST feed's timestamp skew against true UTC."
        );

        sqlx::query("DELETE FROM train_movement_events WHERE trains_id = $1")
            .bind(trains_id)
            .execute(&pool)
            .await
            .ok();
        sqlx::query("DELETE FROM stanox_crs WHERE tiploc LIKE 'TEST-JRN-SKEW-%'")
            .execute(&pool)
            .await
            .ok();
        sqlx::query("DELETE FROM trains WHERE id = $1")
            .bind(trains_id)
            .execute(&pool)
            .await
            .ok();
    }

    /// The non-skewed, legitimate case: TRUST's own `planned_timestamp` for
    /// this event genuinely agrees with the correctly-converted CIF
    /// schedule time. This fix must not change the computed delay for this,
    /// the normal case -- asserts the same value old and new code both
    /// produce.
    #[tokio::test]
    #[ignore = "requires a live database; run with `DATABASE_URL=... cargo test -p api \
                build_journey_stops_delay_unaffected_when_trust_and_cif_timestamps_agree \
                -- --ignored --test-threads=1`"]
    async fn build_journey_stops_delay_unaffected_when_trust_and_cif_timestamps_agree() {
        let pool = connect().await;
        let service_date: NaiveDate = "2026-09-08".parse().unwrap();
        let trains_id =
            crate::data::trains::find_or_create_train(&pool, "TEST-JRN-NOSKEW", service_date)
                .await
                .expect("find_or_create_train");

        queries::upsert_stanox_crs(
            &pool,
            &[
                common::StanoxCrsRecord {
                    stanox: "TEST-JRN-NOSKEW-1".to_string(),
                    crs: "PAD".to_string(),
                    tiploc: "TEST-JRN-NOSKEW-ORIGIN".to_string(),
                    station_name: "PADDINGTON".to_string(),
                    source_sequence: 1,
                    change_time_minutes: None,
                },
                common::StanoxCrsRecord {
                    stanox: "TEST-JRN-NOSKEW-2".to_string(),
                    crs: "TSC".to_string(),
                    tiploc: "TEST-JRN-NOSKEW-MID".to_string(),
                    station_name: "TEST STATION C".to_string(),
                    source_sequence: 1,
                    change_time_minutes: None,
                },
            ],
        )
        .await
        .expect("seed stanox_crs");

        // Booked arrival 10:00 London on 2026-09-08 (BST) -> 09:00:00Z,
        // and TRUST's own planned_timestamp for the same event agrees
        // exactly -- no upstream skew present.
        let calling_points = serde_json::json!([
            {
                "tiploc": "TEST-JRN-NOSKEW-ORIGIN",
                "kind": "Origin",
                "bookedArrival": null,
                "bookedDeparture": "08:00:00",
                "isHalfMinuteArrival": false,
                "isHalfMinuteDeparture": false
            },
            {
                "tiploc": "TEST-JRN-NOSKEW-MID",
                "kind": "Terminate",
                "bookedArrival": "10:00:00",
                "bookedDeparture": null,
                "isHalfMinuteArrival": false,
                "isHalfMinuteDeparture": false
            }
        ]);

        sqlx::query("DELETE FROM train_movement_events WHERE trains_id = $1")
            .bind(trains_id)
            .execute(&pool)
            .await
            .ok();

        sqlx::query(
            "INSERT INTO train_movement_events \
                (trains_id, dedup_key, msg_type, event_type, loc_crs, planned_timestamp, \
                 actual_timestamp, variation_status, raw_body) \
             VALUES ($1, 'k-noskew-1', '0001', 'ARRIVAL', 'TSC', '2026-09-08T09:00:00Z', \
                     '2026-09-08T09:06:00Z', 'LATE', '{}'::jsonb)",
        )
        .bind(trains_id)
        .execute(&pool)
        .await
        .expect("seed train_movement_events");

        let stops = build_journey_stops(
            &pool,
            trains_id,
            "TEST-JRN-NOSKEW",
            service_date,
            Some(&calling_points),
            None,
            &[],
            None,
            None,
            None,
        )
        .await
        .expect("build_journey_stops")
        .expect("Some stops from calling_points_json");

        assert_eq!(stops.len(), 2);
        assert_eq!(stops[1].crs.as_deref(), Some("TSC"));
        assert_eq!(
            stops[1].delay_minutes,
            Some(6),
            "TRUST's own planned_timestamp (09:00Z) matches the CIF schedule (09:00Z) here, \
             so diffing against either basis gives the same, correct 6-minutes-late result"
        );

        sqlx::query("DELETE FROM train_movement_events WHERE trains_id = $1")
            .bind(trains_id)
            .execute(&pool)
            .await
            .ok();
        sqlx::query("DELETE FROM stanox_crs WHERE tiploc LIKE 'TEST-JRN-NOSKEW-%'")
            .execute(&pool)
            .await
            .ok();
        sqlx::query("DELETE FROM trains WHERE id = $1")
            .bind(trains_id)
            .execute(&pool)
            .await
            .ok();
    }

    /// A movement event that's missing its own `planned_timestamp` (some
    /// TRUST messages omit it) must NOT fall back to diffing against the
    /// CIF-derived `scheduled_arrival`/`scheduled_departure` -- that
    /// fallback is exactly the cross-basis bug this fix removes. Instead
    /// `delay_minutes` is `None` ("delay unknown"), matching this
    /// function's established "don't guess when data is incomplete"
    /// convention (the same convention behind the `_ => None` arm and the
    /// "silently drops" test above).
    #[tokio::test]
    #[ignore = "requires a live database; run with `DATABASE_URL=... cargo test -p api \
                build_journey_stops_delay_is_none_when_events_own_planned_timestamp_is_missing \
                -- --ignored --test-threads=1`"]
    async fn build_journey_stops_delay_is_none_when_events_own_planned_timestamp_is_missing() {
        let pool = connect().await;
        let service_date: NaiveDate = "2026-09-08".parse().unwrap();
        let trains_id =
            crate::data::trains::find_or_create_train(&pool, "TEST-JRN-NOPLAN", service_date)
                .await
                .expect("find_or_create_train");

        queries::upsert_stanox_crs(
            &pool,
            &[
                common::StanoxCrsRecord {
                    stanox: "TEST-JRN-NOPLAN-1".to_string(),
                    crs: "PAD".to_string(),
                    tiploc: "TEST-JRN-NOPLAN-ORIGIN".to_string(),
                    station_name: "PADDINGTON".to_string(),
                    source_sequence: 1,
                    change_time_minutes: None,
                },
                common::StanoxCrsRecord {
                    stanox: "TEST-JRN-NOPLAN-2".to_string(),
                    crs: "TSD".to_string(),
                    tiploc: "TEST-JRN-NOPLAN-MID".to_string(),
                    station_name: "TEST STATION D".to_string(),
                    source_sequence: 1,
                    change_time_minutes: None,
                },
            ],
        )
        .await
        .expect("seed stanox_crs");

        let calling_points = serde_json::json!([
            {
                "tiploc": "TEST-JRN-NOPLAN-ORIGIN",
                "kind": "Origin",
                "bookedArrival": null,
                "bookedDeparture": "08:00:00",
                "isHalfMinuteArrival": false,
                "isHalfMinuteDeparture": false
            },
            {
                "tiploc": "TEST-JRN-NOPLAN-MID",
                "kind": "Terminate",
                "bookedArrival": "10:00:00",
                "bookedDeparture": null,
                "isHalfMinuteArrival": false,
                "isHalfMinuteDeparture": false
            }
        ]);

        sqlx::query("DELETE FROM train_movement_events WHERE trains_id = $1")
            .bind(trains_id)
            .execute(&pool)
            .await
            .ok();

        // `planned_timestamp` explicitly NULL, `actual_timestamp` present.
        sqlx::query(
            "INSERT INTO train_movement_events \
                (trains_id, dedup_key, msg_type, event_type, loc_crs, planned_timestamp, \
                 actual_timestamp, variation_status, raw_body) \
             VALUES ($1, 'k-noplan-1', '0001', 'ARRIVAL', 'TSD', NULL, \
                     '2026-09-08T09:06:00Z', 'LATE', '{}'::jsonb)",
        )
        .bind(trains_id)
        .execute(&pool)
        .await
        .expect("seed train_movement_events");

        let stops = build_journey_stops(
            &pool,
            trains_id,
            "TEST-JRN-NOPLAN",
            service_date,
            Some(&calling_points),
            None,
            &[],
            None,
            None,
            None,
        )
        .await
        .expect("build_journey_stops")
        .expect("Some stops from calling_points_json");

        assert_eq!(stops.len(), 2);
        assert_eq!(stops[1].crs.as_deref(), Some("TSD"));
        assert_eq!(
            stops[1].actual_arrival,
            "2026-09-08T09:06:00Z".parse().ok(),
            "the actual time itself is still shown even without a planned_timestamp"
        );
        assert_eq!(
            stops[1].delay_minutes, None,
            "no planned_timestamp on this event -> delay unknown, NOT a fallback diff \
             against the CIF-derived scheduled_arrival (which would reintroduce the \
             cross-basis bug this fix removes)"
        );

        sqlx::query("DELETE FROM train_movement_events WHERE trains_id = $1")
            .bind(trains_id)
            .execute(&pool)
            .await
            .ok();
        sqlx::query("DELETE FROM stanox_crs WHERE tiploc LIKE 'TEST-JRN-NOPLAN-%'")
            .execute(&pool)
            .await
            .ok();
        sqlx::query("DELETE FROM trains WHERE id = $1")
            .bind(trains_id)
            .execute(&pool)
            .await
            .ok();
    }

    #[tokio::test]
    #[ignore = "requires a live database; run with `DATABASE_URL=... cargo test -p api \
                build_journey_stops_estimates_only_the_unreported_stop_from_the_current_delay \
                -- --ignored --test-threads=1`"]
    async fn build_journey_stops_estimates_only_the_unreported_stop_from_the_current_delay() {
        let pool = connect().await;
        let service_date: NaiveDate = "2026-09-08".parse().unwrap();
        let trains_id =
            crate::data::trains::find_or_create_train(&pool, "TEST-JRN-EST", service_date)
                .await
                .expect("find_or_create_train");

        queries::upsert_stanox_crs(
            &pool,
            &[
                common::StanoxCrsRecord {
                    stanox: "TEST-JRN-EST-1".to_string(),
                    crs: "EUS".to_string(),
                    tiploc: "TEST-JRN-EST-EUSTON".to_string(),
                    station_name: "EUSTON".to_string(),
                    source_sequence: 1,
                    change_time_minutes: None,
                },
                common::StanoxCrsRecord {
                    stanox: "TEST-JRN-EST-2".to_string(),
                    crs: "CRE".to_string(),
                    tiploc: "TEST-JRN-EST-CREWE".to_string(),
                    station_name: "CREWE".to_string(),
                    source_sequence: 1,
                    change_time_minutes: None,
                },
            ],
        )
        .await
        .expect("seed stanox_crs");

        let calling_points = serde_json::json!([
            {
                "tiploc": "TEST-JRN-EST-EUSTON",
                "kind": "Origin",
                "bookedArrival": null,
                "bookedDeparture": "09:00:00",
                "isHalfMinuteArrival": false,
                "isHalfMinuteDeparture": false
            },
            {
                "tiploc": "TEST-JRN-EST-CREWE",
                "kind": "Terminate",
                "bookedArrival": "10:30:00",
                "bookedDeparture": null,
                "isHalfMinuteArrival": false,
                "isHalfMinuteDeparture": false
            }
        ]);

        // Only the ORIGIN has a reported movement -- CREWE (the terminus)
        // has no live data at all, so it's the one this test expects an
        // estimate on.
        sqlx::query("DELETE FROM train_movement_events WHERE trains_id = $1")
            .bind(trains_id)
            .execute(&pool)
            .await
            .ok();
        sqlx::query(
            "INSERT INTO train_movement_events \
                (trains_id, dedup_key, msg_type, event_type, loc_crs, planned_timestamp, \
                 actual_timestamp, variation_status, raw_body) \
             VALUES ($1, 'k-est', '0003', 'DEPARTURE', 'EUS', '2026-09-08T09:00:00Z', \
                     '2026-09-08T09:06:00Z', 'LATE', '{}'::jsonb)",
        )
        .bind(trains_id)
        .execute(&pool)
        .await
        .expect("seed train_movement_events");

        let stops = build_journey_stops(
            &pool,
            trains_id,
            "TEST-JRN-EST",
            service_date,
            Some(&calling_points),
            Some(6),
            &[],
            None,
            None,
            None,
        )
        .await
        .expect("build_journey_stops")
        .expect("Some stops from calling_points_json");

        assert_eq!(stops.len(), 2);
        assert_eq!(stops[0].crs.as_deref(), Some("EUS"));
        assert!(
            stops[0].actual_departure.is_some(),
            "the origin's departure was actually reported"
        );
        assert_eq!(
            stops[0].estimated_departure, None,
            "a confirmed actual_departure must never also carry an estimate"
        );

        assert_eq!(stops[1].crs.as_deref(), Some("CRE"));
        assert_eq!(
            stops[1].actual_arrival, None,
            "the terminus was never reported"
        );
        assert_eq!(
            stops[1].estimated_arrival,
            Some(stops[1].timetable.working_minute_arrival.unwrap() + Duration::minutes(6)),
            "an unreported stop's estimate is its scheduled time + the current delay"
        );
        // `scheduled_arrival` is 10:30 LONDON time on this (BST) service
        // date -- 09:30 UTC -- so the estimate above is 09:36 UTC.
        assert!(!may_have_arrived(
            &stops,
            "2026-09-08T09:45:00Z".parse().unwrap()
        ));
        assert!(may_have_arrived(
            &stops,
            "2026-09-08T10:00:00Z".parse().unwrap()
        ));

        sqlx::query("DELETE FROM train_movement_events WHERE trains_id = $1")
            .bind(trains_id)
            .execute(&pool)
            .await
            .ok();
        sqlx::query("DELETE FROM stanox_crs WHERE tiploc LIKE 'TEST-JRN-EST-%'")
            .execute(&pool)
            .await
            .ok();
        sqlx::query("DELETE FROM trains WHERE id = $1")
            .bind(trains_id)
            .execute(&pool)
            .await
            .ok();
    }
}
