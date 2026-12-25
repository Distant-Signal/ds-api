//! `GET /public/stations/{crs}/board[?board=departures|arrivals]`: a
//! station's next departures (the default) or arrivals, the published
//! timetable with Darwin's live times and platforms laid over it (DS-638,
//! DS-765; docs/station-board.md has the design, the platform precedence,
//! the London termini policy and the licence assumption).
//!
//! Off by default: with `STATION_BOARD_ENABLED` unset or `false` the route
//! answers `404`.
//!
//! Batched reads, whatever the board's size: the timetable rows
//! (`schedule_destination_departures`: for departures the search
//! `GET /public/trains/search` and `schedule-departures` use, for arrivals
//! the calls at the station over the calling-point index plus the trains
//! that end there over the primary key's `(service_date, destination_crs)`
//! prefix), Darwin's locations at the station for those trains
//! (`darwin_services_uid_ssd`, then `darwin_calls`' primary key), before that
//! its calls at the station by booked time for the trains running late
//! (`data::station_board::late_trains`), and the CIF
//! booked platforms (`schedule_calling_points_full`'s primary key), plus the
//! station's TIPLOCs and the names. The station's LDBWS board
//! (`station_samples`, a departures board) is read only for the departures
//! board, and only when some row has no Darwin platform and no Darwin word
//! that it is hidden. For the departures with no public platform of their own,
//! the inbound working's arrival platform is read in batches too
//! (`data::station_board::inbound_platforms`: the turnaround keys, the
//! inbound's Darwin calls and, when Darwin has none, TRUST's arrival), giving
//! a labelled `likely` platform.

use std::cmp::Reverse;
use std::collections::HashMap;
use std::sync::{Arc, LazyLock};

use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::{Extension, Json};
use chrono::{NaiveDate, NaiveTime, Timelike};
use common::transit::TransitAttribution;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sqlx::PgPool;

use crate::app::{App, Router};
use crate::data::schedule_services::{
    self, OptionalServiceModeFields, ServiceMode, ServiceModeFields,
};
use crate::data::station_board::{
    self, Band, BoardCall, BoardKind, BoardPlatformBasis, BoardPlatformStatus, BoardStatus,
    BookedCall, LDBWS_MAX_AGE_MINUTES, LdbwsKey, LiveStatus, ResolvedPlatform, Settings,
};
use crate::data::station_board_confidence::{self, PlatformConfidence};
use crate::data::station_board_live;
use crate::data::{crs_groups, journey_alternatives, queries, train_reasons};
use crate::render::{NATIONAL_RAIL_CREDIT, RDM_LICENCE, public_else_working};
use crate::routes::departures::board_depart_from;
use crate::routes::trains::boards::{BOARD_COLUMNS, BoardRow as ScheduleRow};
use crate::routes::trains::{
    check_known_operators, check_search_date, normalize_crs, parse_date, parse_operators,
};
use ds_store::station_groups::StationGroups;

/// The rows a board has when `limit` is not given.
const DEFAULT_LIMIT: u32 = 8;
/// The most rows a board may ask for; a larger `limit` is clamped.
const MAX_LIMIT: u32 = 30;
/// How far back from now the timetable is read whatever Darwin says, in
/// minutes: as long as a booked-only train is held
/// (`station_board::BOOKED_ONLY_HOLD_MINUTES`).
const LOOKBACK_MINUTES: i32 = 15;
/// Rows read beyond `limit`: the look-back's, and the ones that have left.
const EXTRA_ROWS: i64 = 40;
/// How far back from now a train Darwin still expects is looked for, in
/// minutes. Darwin's times are clock times, so a train 12 hours late reads as
/// early: there is nothing further back to find.
const LATE_LOOKBACK_MINUTES: i32 = 720;
/// How long a stop may be for a late arrival to be found by its departure,
/// in minutes.
const LONGEST_STOP_MINUTES: i64 = 120;
/// How far a call's public (GBTT) arrival may sit from its working one for
/// the arrivals read's index range to still reach it, in minutes: the same
/// hour `queries::PUBLIC_WORKING_SLACK_MINUTES` measured for departures.
const PUBLIC_ARRIVAL_SLACK_MINUTES: i32 = 60;

/// `Cache-Control` of a board: the edge may keep it 20 s, then serve it
/// stale for 30 s while it refreshes.
const CACHE_CONTROL: &str = "public, s-maxage=20, stale-while-revalidate=30";

pub fn router() -> Router {
    router_with(station_board::settings().clone())
}

/// The route with `settings` (tests pick the switch; [`router`] reads the
/// environment).
pub(crate) fn router_with(settings: Settings) -> Router {
    Router::new()
        .route(
            "/stations/{crs}/board",
            axum::routing::get(get_station_board),
        )
        .layer(Extension(Arc::new(settings)))
}

/// Query string. Unknown keys are ignored, as for `/departures`, so a
/// client's cache-buster keeps working.
#[derive(Debug, Deserialize)]
struct BoardParams {
    limit: Option<String>,
    date: Option<String>,
    operator: Option<String>,
    board: Option<String>,
}

/// One row of the board.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, ts_rs::TS)]
#[serde(rename_all = "camelCase")]
#[ts(rename = "StationBoardDeparture")]
pub(crate) struct StationBoardDepartureJson {
    /// The CIF train UID, for `GET /Train/by-uid/{uid}/{serviceDate}`.
    uid: String,
    service_date: String,
    /// The booked time shown to the public, `HH:MM`, on day `dayOffset`
    /// (1 after the service date's midnight).
    scheduled: String,
    day_offset: u32,
    /// Darwin's actual or forecast time, `HH:MM`; `null` with no live data.
    expected: Option<String>,
    expected_day_offset: Option<u32>,
    /// The CRS of the station the call is at: the board's own CRS, or on a
    /// platform group's board (St Pancras `STP`, Paddington `PAD`) the
    /// member the train calls at (`SPL`, `SPX`, `PDX`).
    station_crs: String,
    /// A short label for a member's calls on its group's board
    /// ("Eurostar", "Crossrail platforms", "High level"), read from the
    /// member's name; `null` for the group's own calls, on a board that is
    /// not a group's, and for a member whose name says nothing to tell it
    /// apart (then `stationCrs` is all there is). Show it beside the row.
    station_label: Option<String>,
    destination_crs: Option<String>,
    destination_name: Option<String>,
    /// For a loop (circular) working, the apex of the loop, e.g. "Hounslow"
    /// for a "London Waterloo" departure from London Waterloo: render
    /// "London Waterloo via Hounslow". Derived from the timetable's calling
    /// pattern; `null` for every other service (and when none can be found).
    via: Option<String>,
    /// ATOC code.
    operator: Option<String>,
    operator_name: Option<String>,
    headcode: Option<String>,
    /// Never a platform Darwin hides from the public for this call. With
    /// `platformStatus` `likely` it is a prediction, not an announcement:
    /// show it labelled as such.
    platform: Option<String>,
    platform_status: BoardPlatformStatus,
    /// What a `likely` platform rests on (`inbound`: the working that forms
    /// this service arrives there; `booked`: the timetable's plan); `null`
    /// for every other status.
    platform_basis: Option<BoardPlatformBasis>,
    /// How far to trust a `likely` platform (`strong`: the inbound working's
    /// platform and the timetable's agree; `weak`: the timetable's alone,
    /// where it is often wrong; `standard`: any other prediction); `null`
    /// for every other status.
    platform_confidence: Option<PlatformConfidence>,
    status: BoardStatus,
    delay_minutes: Option<u32>,
    /// Darwin's last forecast time has passed with no report since, so
    /// `expected` and `delayMinutes` are `null`. Tells a `booked` row that
    /// was running to time from one with no live data (`false`).
    overdue: bool,
    is_cancelled: bool,
    cancel_reason: Option<String>,
    // Both fields are left out where what the service is is unknown.
    #[serde(flatten)]
    service: OptionalServiceModeFields,
}

/// One row of the arrivals board: a [`StationBoardDepartureJson`]'s fields,
/// with the origin, and `scheduled` / `expected` the arrival.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, ts_rs::TS)]
#[serde(rename_all = "camelCase")]
#[ts(rename = "StationBoardArrival")]
pub(crate) struct StationBoardArrivalJson {
    /// The CIF train UID, for `GET /Train/by-uid/{uid}/{serviceDate}`.
    uid: String,
    service_date: String,
    /// The booked ARRIVAL shown to the public, `HH:MM`, on day `dayOffset`
    /// (1 after the service date's midnight).
    scheduled: String,
    day_offset: u32,
    /// Darwin's actual or forecast arrival, `HH:MM`; `null` with no live
    /// data.
    expected: Option<String>,
    expected_day_offset: Option<u32>,
    /// The station the arrival is at, as on a departure.
    station_crs: String,
    /// As on a departure: a member's label on its group's board, else `null`.
    station_label: Option<String>,
    /// Where the train started its journey.
    origin_crs: Option<String>,
    origin_name: Option<String>,
    /// Where the train ends its journey: this station's own code when it
    /// terminates here.
    destination_crs: Option<String>,
    destination_name: Option<String>,
    /// For a loop (circular) working, whose origin is also its destination,
    /// the apex of the loop (see the departures row's `via`); else `null`.
    via: Option<String>,
    /// The train ends its journey at this station.
    terminates: bool,
    /// ATOC code.
    operator: Option<String>,
    operator_name: Option<String>,
    headcode: Option<String>,
    /// As on a departure: never a platform Darwin hides; `likely` is a
    /// prediction.
    platform: Option<String>,
    platform_status: BoardPlatformStatus,
    /// What a `likely` platform rests on; `null` for every other status.
    platform_basis: Option<BoardPlatformBasis>,
    /// How far to trust a `likely` platform, as on a departure; `null` for
    /// every other status.
    platform_confidence: Option<PlatformConfidence>,
    status: BoardStatus,
    delay_minutes: Option<u32>,
    /// Darwin's last forecast time has passed with no report since, so
    /// `expected` and `delayMinutes` are `null`. Tells a `booked` row that
    /// was running to time from one with no live data (`false`).
    overdue: bool,
    is_cancelled: bool,
    cancel_reason: Option<String>,
    // Both fields are left out where what the service is is unknown.
    #[serde(flatten)]
    service: OptionalServiceModeFields,
}

/// The body of the route.
#[derive(Debug, Clone, Serialize, ts_rs::TS)]
#[serde(rename_all = "camelCase")]
#[ts(rename = "StationBoard")]
pub(crate) struct StationBoardResponse {
    crs: String,
    name: Option<String>,
    /// Present when `crs` is a member of a platform group (`SPL`, `PDX`):
    /// the group's public CRS, whose board has this station's calls and the
    /// other members' (link to it). This board stays this member's alone.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    parent_crs: Option<String>,
    service_date: String,
    /// When this board was built, RFC 3339 UTC.
    generated_at: String,
    /// Which board this is: the `board` asked for.
    board: BoardKind,
    /// The departures board's rows; empty on the arrivals board.
    departures: Vec<StationBoardDepartureJson>,
    /// The arrivals board's rows; absent on the departures board.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    arrivals: Option<Vec<StationBoardArrivalJson>>,
    /// More rows are on the board than the `limit` served, in the window
    /// asked for: upcoming ones after the last one shown, or late ones left
    /// out to make room for those. A larger `limit` (at most 30) shows more
    /// of them; there is no cursor.
    has_more: bool,
    /// Whether the board's live times can be trusted: `false` when the
    /// Darwin feed has been silent past the stale limit (outside its normal
    /// nightly gap), so `booked` rows mean "no live word", not "on time".
    /// Always `true` while `STATION_BOARD_LIVE_STALE_NOTE` is off.
    live_data_available: bool,
    /// When the newest live message was received, RFC 3339 UTC; present
    /// only with the note on and a marker to report.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    live_data_as_of: Option<String>,
    /// The credits the data needs; republish them with it.
    attribution: Vec<TransitAttribution>,
}

type Failure = (StatusCode, String);

fn not_found() -> Failure {
    (StatusCode::NOT_FOUND, "not found".to_string())
}

#[expect(
    clippy::needless_pass_by_value,
    reason = "used as a map_err callback, which passes the error by value"
)]
fn internal_error(err: anyhow::Error) -> Failure {
    if let Some(unavailable) = crate::unavailable::response_for(&err) {
        return unavailable;
    }
    tracing::error!(error = ?err, "station board query failed");
    (
        StatusCode::INTERNAL_SERVER_ERROR,
        "query failed".to_string(),
    )
}

/// `limit`: 1 to [`MAX_LIMIT`], a larger one clamped; anything else is a
/// `400`.
fn parse_limit(raw: Option<&str>) -> Result<u32, Failure> {
    let Some(raw) = raw.map(str::trim).filter(|s| !s.is_empty()) else {
        return Ok(DEFAULT_LIMIT);
    };
    match raw.parse::<u32>() {
        Ok(0) | Err(_) => Err((
            StatusCode::BAD_REQUEST,
            format!("limit must be a whole number from 1 to {MAX_LIMIT}"),
        )),
        Ok(limit) => Ok(limit.min(MAX_LIMIT)),
    }
}

/// `board`: `departures` (the default) or `arrivals`; anything else is a
/// `400`.
fn parse_board(raw: Option<&str>) -> Result<BoardKind, Failure> {
    let Some(raw) = raw.map(str::trim).filter(|s| !s.is_empty()) else {
        return Ok(BoardKind::Departures);
    };
    BoardKind::parse(raw).ok_or_else(|| {
        (
            StatusCode::BAD_REQUEST,
            "board must be departures or arrivals".to_string(),
        )
    })
}

async fn get_station_board(
    State(app): State<App>,
    Extension(settings): Extension<Arc<Settings>>,
    Path(crs): Path<String>,
    Query(params): Query<BoardParams>,
) -> Result<(HeaderMap, Json<StationBoardResponse>), Failure> {
    if !settings.enabled {
        return Err(not_found());
    }
    let crs = normalize_crs("crs", &crs)?;
    let limit = parse_limit(params.limit.as_deref())?;
    let kind = parse_board(params.board.as_deref())?;
    let now = super::london_now();
    let today = now.date_naive();
    let service_date = match params.date.as_deref() {
        None => today,
        Some(raw) => {
            let date = parse_date(raw)?;
            check_search_date(&app, date, today).await?;
            date
        }
    };
    let operators = parse_operators(params.operator.as_deref())?;
    if let Some(codes) = &operators {
        check_known_operators(&app, codes, &[service_date]).await?;
    }
    let groups = crs_groups::current();
    let query = BoardQuery {
        crs: &crs,
        service_date,
        today,
        now,
        limit,
        operators: operators.as_deref(),
        kind,
        groups: &groups,
    };
    let mut board = build_board(&app.database, &settings, &query)
        .await
        .map_err(internal_error)?
        .ok_or_else(|| {
            (
                StatusCode::NOT_FOUND,
                format!("no timetable data for station: {crs}"),
            )
        })?;
    let live = station_board_live::live_data(&app.database, &settings.live_note, now.to_utc())
        .await
        .map_err(internal_error)?;
    board.live_data_available = live.available;
    board.live_data_as_of = live
        .as_of
        .map(|at| at.to_rfc3339_opts(chrono::SecondsFormat::Secs, true));
    let mut headers = HeaderMap::new();
    headers.insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static(CACHE_CONTROL),
    );
    Ok((headers, Json(board)))
}

/// What one board is built for.
struct BoardQuery<'a> {
    crs: &'a str,
    service_date: NaiveDate,
    today: NaiveDate,
    now: chrono::DateTime<chrono::FixedOffset>,
    limit: u32,
    operators: Option<&'a [String]>,
    kind: BoardKind,
    /// The station groups (`station_crs_groups`) this board reads with.
    groups: &'a StationGroups,
}

/// A timetable row, parsed.
struct BoardRow {
    /// The CRS of the member station the call is at (`origin_crs` of the
    /// departures row, or the terminus' destination).
    station_crs: String,
    uid: String,
    service_date: NaiveDate,
    /// The working time of the call's visit the board shows: the departure,
    /// or the arrival on the arrivals board.
    working: NaiveTime,
    /// The shown (public) time (the departure, or on the arrivals board the
    /// arrival), `HH:MM`, and its day offset.
    shown: String,
    day_offset: u32,
    /// Minutes from the service date's midnight to the shown time.
    shown_total: u32,
    destination_crs: String,
    /// The train's true origin (arrivals board only).
    origin_crs: Option<String>,
    /// The train ends here (arrivals board only).
    terminates: bool,
    operator: Option<String>,
    headcode: Option<String>,
}

fn parse_row(row: &Value, station_crs: &str) -> Option<BoardRow> {
    let text = |key: &str| row.get(key).and_then(Value::as_str);
    let uid = text("uid")?.to_string();
    let service_date = NaiveDate::parse_from_str(text("service_date")?, "%Y-%m-%d").ok()?;
    let working = NaiveTime::parse_from_str(text("scheduled")?, "%H:%M:%S").ok()?;
    let working_offset = row.get("day_offset").and_then(Value::as_u64).unwrap_or(0);
    let (shown, offset) = public_else_working(row, "public_departure", "scheduled", working_offset);
    let shown = shown?;
    let time = NaiveTime::parse_from_str(&shown, "%H:%M").ok()?;
    let day_offset = u32::try_from(offset).ok()?;
    Some(BoardRow {
        station_crs: station_crs.to_string(),
        uid,
        service_date,
        working,
        shown_total: day_offset * 1440 + time.hour() * 60 + time.minute(),
        shown,
        day_offset,
        destination_crs: text("destination_crs")?.to_string(),
        origin_crs: None,
        terminates: false,
        operator: text("operator_atoc").map(str::to_string),
        headcode: text("headcode").map(str::to_string),
    })
}

/// Minutes from the board's service date's midnight to the row's shown
/// time, negative for a row of an earlier service date (its own clock runs
/// a day ahead), for ordering rows of two dates.
fn board_total(row: &BoardRow, board_date: NaiveDate) -> i64 {
    board_minute(row.shown_total, row.service_date, board_date)
}

/// Minute `total` of `service_date`'s clock on the clock of the board's
/// service date.
fn board_minute(total: u32, service_date: NaiveDate, board_date: NaiveDate) -> i64 {
    i64::from(total) + (service_date - board_date).num_days() * 1440
}

fn minute_of(time: NaiveTime) -> u32 {
    time.hour() * 60 + time.minute()
}

/// The shown time of `total` minutes since the service date's midnight:
/// `HH:MM` and the day offset.
fn clock(total: u32) -> (String, u32) {
    let minute = total % 1440;
    (
        format!("{:02}:{:02}", minute / 60, minute % 60),
        total / 1440,
    )
}

/// Whether the LDBWS board can name this row's platform: its calendar day
/// is today, which is the only day a station's live board speaks for.
fn is_today(row: &BoardRow, today: NaiveDate) -> bool {
    row.service_date + chrono::Duration::days(i64::from(row.day_offset)) == today
}

/// The minutes late, as time passed and not as the clock reads: across a
/// clock change the two differ by an hour. A time in the hour that comes
/// twice is taken as the first.
fn delay_minutes(row: &BoardRow, status: &LiveStatus) -> Option<u32> {
    let by_the_clock = status.delay_minutes?;
    let instant = |total: u32| {
        let date = row.service_date + chrono::Duration::days(i64::from(total / 1440));
        let time = NaiveTime::from_hms_opt(total / 60 % 24, total % 60, 0)?;
        Some(common::rail_day::london_to_utc(date, time))
    };
    let passed = match (instant(status.expected_total?), instant(row.shown_total)) {
        (Some(expected), Some(booked)) if by_the_clock > 0 => (expected - booked).num_minutes(),
        _ => return Some(by_the_clock),
    };
    Some(u32::try_from(passed).unwrap_or(by_the_clock))
}

/// What each timetable row's live data says, and what it is, by position in
/// the rows.
struct Live<'a> {
    darwin: Option<&'a BoardCall>,
    booked: Option<&'a BookedCall>,
    /// What the service is, `None` where that is unknown.
    mode: Option<ServiceMode>,
}

impl Live<'_> {
    /// A bus or ferry. One of unknown mode is not: the headcode has
    /// already told those (`ServiceMode::from_headcode`), and a train must
    /// not lose its platform because its mode could not be read.
    fn is_bus_or_ferry(&self) -> bool {
        self.mode.is_some_and(ServiceMode::is_timetable_only)
    }
}

/// Whether Darwin has no public platform for the call: no call, a blank
/// one or a hidden one, and the call is not cancelled.
fn has_no_public_platform(darwin: Option<&BoardCall>) -> bool {
    darwin.is_none_or(|call| {
        let view = call.platform_view_on(BoardKind::Departures);
        !view.cancelled && (view.hidden || view.platform.is_none_or(|p| p.trim().is_empty()))
    })
}

/// The LDBWS platform for the rows that can still use one, by position
/// (module docs: only when some row has neither a Darwin platform nor a
/// Darwin word that it is hidden, and only from a fresh board).
async fn ldbws_platforms(
    pool: &PgPool,
    query: &BoardQuery<'_>,
    rows: &[BoardRow],
    live: &[Live<'_>],
) -> anyhow::Result<HashMap<usize, String>> {
    let needs = |live: &Live<'_>| match live.darwin {
        None => true,
        Some(call) => {
            let view = call.platform_view_on(BoardKind::Departures);
            !(view.cancelled || view.hidden || view.platform.is_some_and(|p| !p.trim().is_empty()))
        }
    };
    let candidates: Vec<usize> = (0..rows.len())
        .filter(|&i| is_today(&rows[i], query.today) && !live[i].is_bus_or_ferry())
        .collect();
    if !candidates.iter().any(|&i| needs(&live[i])) {
        return Ok(HashMap::new());
    }
    let Some(sample) = queries::latest_station_sample(pool, query.crs).await? else {
        return Ok(HashMap::new());
    };
    let age = query.now.to_utc() - sample.polled_at;
    if age > chrono::Duration::minutes(LDBWS_MAX_AGE_MINUTES) {
        return Ok(HashMap::new());
    }
    let keys: Vec<LdbwsKey<'_>> = candidates
        .iter()
        .map(|&i| LdbwsKey {
            headcode: rows[i].headcode.as_deref(),
            shown: &rows[i].shown,
            destination_crs: &rows[i].destination_crs,
        })
        .collect();
    Ok(station_board::match_ldbws(&sample.departures, &keys)
        .into_iter()
        .map(|(key_index, platform)| (candidates[key_index], platform))
        .filter(|(i, _)| needs(&live[*i]))
        .collect())
}

/// The first minute of the board still shown, and the first read: the
/// board's own `depart_from` (train-day minutes of the service date) and
/// that less the look-back, negative where that is before the service date's
/// midnight.
fn board_window(query: &BoardQuery<'_>) -> (i32, i32) {
    let threshold = board_depart_from(query.service_date, query.today, query.now.time());
    let lookback = if query.service_date <= query.today {
        LOOKBACK_MINUTES
    } else {
        0
    };
    (threshold, threshold - lookback)
}

/// The service dates whose trains can be on the board, each with the minutes
/// its clock is ahead of the board's: the board's own and, for today, the
/// one before.
fn board_dates(query: &BoardQuery<'_>) -> Vec<(NaiveDate, i64)> {
    let previous = query
        .service_date
        .pred_opt()
        .filter(|_| query.service_date == query.today);
    std::iter::once((query.service_date, 0))
        .chain(previous.map(|date| (date, 1440)))
        .collect()
}

/// The parts of the board's service dates' clocks that hold the minutes
/// `from..to` of the board's: a date's trains run into the day after it.
fn bands(query: &BoardQuery<'_>, from: i64, to: i64) -> Vec<Band> {
    let mut out = Vec::new();
    for (service_date, ahead) in board_dates(query) {
        for shift in [ahead, ahead - 1440] {
            let clamp = |minute: i64| u32::try_from((minute + shift).clamp(0, 1440)).unwrap_or(0);
            let (from, to) = (clamp(from), clamp(to));
            if from < to {
                out.push(Band {
                    service_date,
                    from,
                    to,
                });
            }
        }
    }
    out
}

/// The timetable rows of the trains `$2` on the date `$1` at the stations
/// `$3`, of the operators `$4` (all when `NULL`): their departures.
static LATE_DEPARTURE_ROWS_SQL: LazyLock<String> = LazyLock::new(|| {
    format!(
        "{} AND can_board IS NOT FALSE",
        late_rows_sql("", "origin_crs")
    )
});
/// The same trains' calls there, for the arrivals board.
static LATE_CALL_ROWS_SQL: LazyLock<String> = LazyLock::new(|| {
    format!(
        "{} AND can_alight IS NOT FALSE",
        late_rows_sql("", "origin_crs")
    )
});
/// The same trains' ends there, one row each.
static LATE_TERMINI_ROWS_SQL: LazyLock<String> = LazyLock::new(|| {
    format!(
        "{} ORDER BY train_uid, day_offset, scheduled",
        late_rows_sql("DISTINCT ON (train_uid)", "destination_crs")
    )
});

fn late_rows_sql(distinct: &str, station: &str) -> String {
    format!(
        "SELECT {distinct} {BOARD_COLUMNS} FROM schedule_destination_departures \
         WHERE service_date = $1 AND train_uid = ANY($2) AND {station} = ANY($3) \
           AND ($4::text[] IS NULL OR operator_atoc = ANY($4))"
    )
}

/// The rows of the trains booked before the board's window (up to
/// [`LATE_LOOKBACK_MINUTES`] ago) that Darwin still expects: Darwin's calls
/// at the station say which (`station_board::late_trains`), then the
/// timetable gives those trains' rows. A later date has none.
async fn late_rows(
    pool: &PgPool,
    query: &BoardQuery<'_>,
    members: &[String],
    tiplocs: &[String],
) -> anyhow::Result<Vec<BoardRow>> {
    if query.service_date > query.today {
        return Ok(Vec::new());
    }
    let (threshold, read_from) = board_window(query);
    let from = i64::from(threshold - LATE_LOOKBACK_MINUTES);
    let to = i64::from(read_from);
    let bands = match query.kind {
        BoardKind::Departures => bands(query, from, to),
        BoardKind::Arrivals => bands(query, from, to + LONGEST_STOP_MINUTES),
    };
    let now = minute_of(query.now.time());
    let trains = station_board::late_trains(pool, query.kind, tiplocs, &bands, now).await?;
    let mut rows = Vec::new();
    for (date, _) in board_dates(query) {
        let uids: Vec<&str> = trains
            .iter()
            .filter(|(_, service_date)| *service_date == date)
            .map(|(uid, _)| uid.as_str())
            .collect();
        if uids.is_empty() {
            continue;
        }
        let read = |sql: &'static str| {
            sqlx::query_as::<_, ScheduleRow>(sql)
                .bind(date)
                .bind(&uids)
                .bind(members)
                .bind(query.operators)
                .fetch_all(pool)
        };
        match query.kind {
            BoardKind::Departures => {
                let read = read(&LATE_DEPARTURE_ROWS_SQL).await?;
                rows.extend(read.iter().filter_map(|raw| departure_row(raw, date)));
            }
            BoardKind::Arrivals => {
                let calls = read(&LATE_CALL_ROWS_SQL).await?;
                rows.extend(calls.iter().filter_map(|raw| arrival_row(raw, date, false)));
                let ends = read(&LATE_TERMINI_ROWS_SQL).await?;
                rows.extend(ends.iter().filter_map(|raw| arrival_row(raw, date, true)));
            }
        }
    }
    // Only the late visits of a train that calls more than once.
    rows.retain(|row| (from..to).contains(&board_total(row, query.service_date)));
    Ok(rows)
}

/// A timetable row as a departures board row, as [`parse_row`] reads the
/// search's.
fn departure_row(raw: &ScheduleRow, service_date: NaiveDate) -> Option<BoardRow> {
    let (time, offset) = raw.shown_departure();
    let day_offset = u32::try_from(offset).ok()?;
    Some(BoardRow {
        station_crs: raw.origin_crs.clone(),
        uid: raw.train_uid.clone(),
        service_date,
        working: raw.scheduled,
        shown: time.format("%H:%M").to_string(),
        day_offset,
        shown_total: day_offset * 1440 + minute_of(time),
        destination_crs: raw.destination_crs.clone(),
        origin_crs: None,
        terminates: false,
        operator: raw.operator_atoc.clone(),
        headcode: raw.headcode.clone(),
    })
}

/// The departures board's timetable rows, or `None` when the station has no
/// timetable data for the day. `members` are the CRS codes the board
/// covers (a platform group's members, else the station itself): each is
/// read on its own, an ordered range scan of
/// `schedule_destination_departures_calling_point_idx` as ever (one
/// `= ANY` read would need a sort of the whole day's rows to order them),
/// and the rows are merged on one clock.
async fn departure_rows(
    pool: &PgPool,
    query: &BoardQuery<'_>,
    members: &[String],
) -> anyhow::Result<Option<Vec<BoardRow>>> {
    let (_, read_from) = board_window(query);
    let wanted = i64::from(query.limit) + EXTRA_ROWS;
    let mut rows: Vec<BoardRow> = Vec::new();
    let mut published = false;
    // Just after midnight the look-back starts on the day before, whose
    // trains booked before midnight are a read of their own.
    let mut searches = vec![(query.service_date, read_from.max(0), None)];
    if query.service_date == query.today
        && read_from < 0
        && let Some(previous) = query.service_date.pred_opt()
    {
        searches.push((previous, read_from + 1440, Some(1439)));
    }
    let reads: Vec<(&String, NaiveDate, i32, Option<i32>)> = members
        .iter()
        .flat_map(|member| {
            searches
                .iter()
                .map(move |&(d, from, to)| (member, d, from, to))
        })
        .collect();
    for (member, service_date, depart_from, depart_to) in reads {
        let page = queries::search_schedule_calling_point_departures(
            pool,
            &queries::CallingPointSearch {
                station_crs: member,
                service_date,
                depart_from,
                depart_to,
                true_origin_crs: None,
                terminates_at: None,
                stops_at: None,
                arrive_from: None,
                arrive_to: None,
                operators: query.operators,
                stop_filter: None,
                // Yesterday's trains still running after its midnight, for a
                // board read just after London midnight.
                across_midnight: service_date == query.today,
                after: None,
                limit: wanted,
            },
        )
        .await?;
        // `None`: no timetable published for the date, whichever member.
        let Some(page) = page else {
            if service_date == query.service_date {
                return Ok(None);
            }
            continue;
        };
        published = true;
        rows.extend(
            page.departures
                .iter()
                .filter_map(|row| parse_row(row, member)),
        );
    }
    if !published {
        return Ok(None);
    }
    if rows.is_empty() {
        let mut known = false;
        for member in members {
            known |= queries::schedule_destination_departures_has_station(
                pool,
                member,
                query.service_date,
            )
            .await?;
        }
        if !known {
            return Ok(None);
        }
    }
    sort_and_cut(&mut rows, query, wanted);
    Ok(Some(rows))
}

/// Orders `rows` on the board's clock and keeps the first `wanted`, with
/// one row per call (a call is read once even if a member is listed twice).
fn sort_and_cut(rows: &mut Vec<BoardRow>, query: &BoardQuery<'_>, wanted: i64) {
    rows.sort_by(|a, b| {
        (
            board_total(a, query.service_date),
            a.working,
            &a.uid,
            &a.station_crs,
        )
            .cmp(&(
                board_total(b, query.service_date),
                b.working,
                &b.uid,
                &b.station_crs,
            ))
    });
    rows.dedup_by(|a, b| {
        a.uid == b.uid
            && a.service_date == b.service_date
            && a.working == b.working
            && a.station_crs == b.station_crs
    });
    rows.truncate(usize::try_from(wanted).unwrap_or(usize::MAX));
}

/// The calls at a station with an arrival, for one service date: the day-0
/// band over `schedule_destination_departures_calling_point_idx`
/// (`service_date, origin_crs, scheduled`), narrowed to the working times
/// that can still hold an arrival on the board (`$3`; a call's arrival is
/// never after its own departure, and its public time is within an hour of
/// the working one, so `scheduled >= from - 1h` loses none), and the rows
/// past the date's midnight. `$4` turns the day-0 band off (the previous
/// date reads only its after-midnight rows). A pick-up-only call
/// (`can_alight = false`) is not an arrival, and the train's own origin
/// row has no arrival at all.
static ARRIVAL_CALLS_SQL: LazyLock<String> = LazyLock::new(|| {
    let call = |band: &str| {
        format!(
            "SELECT {BOARD_COLUMNS} FROM schedule_destination_departures \
             WHERE service_date = $1 AND origin_crs = $2 \
               AND can_alight IS NOT FALSE \
               AND (calling_point_arrival IS NOT NULL OR public_calling_point_arrival IS NOT NULL) \
               AND {band}"
        )
    };
    format!(
        "({}) UNION ALL ({})",
        call("$4::bool AND day_offset = 0 AND scheduled >= $3::time"),
        call("day_offset >= 1")
    )
});

/// The trains that end at a station, one row each (the first call read), for
/// one service date: the primary key's `(service_date, destination_crs)`
/// prefix. The terminus has no row of its own (it has no departure), so this
/// is the only way to it. NOTE the cost: every departure-bearing call of
/// every train ending here that day is read (about 10,000 rows for the
/// busiest destination), because no index leads with the arrival time
/// (docs/station-board.md, "How the arrivals board is read").
static ARRIVAL_TERMINI_SQL: LazyLock<String> = LazyLock::new(|| {
    format!(
        "SELECT DISTINCT ON (train_uid) {BOARD_COLUMNS} FROM schedule_destination_departures \
         WHERE service_date = $1 AND destination_crs = $2 \
           AND (destination_arrival IS NOT NULL OR public_destination_arrival IS NOT NULL) \
         ORDER BY train_uid, day_offset, scheduled"
    )
});

/// A timetable row as an arrivals board row: its arrival as shown (public,
/// else working) and the working arrival Darwin's and the CIF's call is
/// found by. `None` when the row has no arrival.
fn arrival_row(raw: &ScheduleRow, service_date: NaiveDate, terminates: bool) -> Option<BoardRow> {
    let ((time, offset), working) = if terminates {
        (
            raw.terminus_arrival()?,
            raw.destination_arrival.or(raw.public_destination_arrival)?,
        )
    } else {
        (
            raw.call_arrival()?,
            raw.calling_point_arrival
                .or(raw.public_calling_point_arrival)?,
        )
    };
    let day_offset = u32::try_from(offset).ok()?;
    Some(BoardRow {
        station_crs: if terminates {
            raw.destination_crs.clone()
        } else {
            raw.origin_crs.clone()
        },
        uid: raw.train_uid.clone(),
        service_date,
        working,
        shown: time.format("%H:%M").to_string(),
        day_offset,
        shown_total: day_offset * 1440 + minute_of(time),
        destination_crs: raw.destination_crs.clone(),
        origin_crs: raw.true_origin_crs.clone(),
        terminates,
        operator: raw.operator_atoc.clone(),
        headcode: raw.headcode.clone(),
    })
}

/// The arrivals board's timetable rows, or `None` when the station has no
/// timetable data for the day: calls and termini of the service date and,
/// for today, of the previous date's trains still running after its
/// midnight, cut to the board's window and operators, in the order of the
/// arrival shown, at most `limit + EXTRA_ROWS`.
async fn arrival_rows(
    pool: &PgPool,
    query: &BoardQuery<'_>,
    members: &[String],
) -> anyhow::Result<Option<Vec<BoardRow>>> {
    let (_, read_from) = board_window(query);
    // The earliest working departure a row on the board can have: an hour
    // under the first minute read (a public time may be an hour off the
    // working one).
    let first_minute = i64::from(read_from - PUBLIC_ARRIVAL_SLACK_MINUTES);
    let mut rows: Vec<BoardRow> = Vec::new();
    let mut any_read = false;
    for (date, ahead) in board_dates(query) {
        // `None`: the date's own day is over by then.
        let first_minute = u32::try_from((first_minute + ahead).max(0)).unwrap_or(0);
        let first_working = NaiveTime::from_hms_opt(first_minute / 60, first_minute % 60, 0);
        let same_day = first_working.is_some();
        let first_working = first_working.unwrap_or(NaiveTime::MIN);
        // Each member on its own, as for departures: its calls (an ordered
        // range of the calling-point index) and its termini.
        let mut calls: Vec<ScheduleRow> = Vec::new();
        let mut termini: Vec<ScheduleRow> = Vec::new();
        for member in members {
            calls.extend(
                sqlx::query_as::<_, ScheduleRow>(ARRIVAL_CALLS_SQL.as_str())
                    .bind(date)
                    .bind(member)
                    .bind(first_working)
                    .bind(same_day)
                    .fetch_all(pool)
                    .await?,
            );
            termini.extend(
                sqlx::query_as::<_, ScheduleRow>(ARRIVAL_TERMINI_SQL.as_str())
                    .bind(date)
                    .bind(member)
                    .fetch_all(pool)
                    .await?,
            );
        }
        any_read |= date == query.service_date && (!calls.is_empty() || !termini.is_empty());
        let keep = |row: &BoardRow| {
            board_total(row, query.service_date) >= i64::from(read_from)
                && query.operators.is_none_or(|codes| {
                    row.operator
                        .as_ref()
                        .is_some_and(|code| codes.contains(code))
                })
        };
        rows.extend(
            calls
                .iter()
                .filter_map(|raw| arrival_row(raw, date, false))
                .filter(|row| keep(row)),
        );
        rows.extend(
            termini
                .iter()
                .filter_map(|raw| arrival_row(raw, date, true))
                .filter(|row| keep(row)),
        );
    }
    if !any_read {
        let mut known = false;
        for member in members {
            known |= has_arrival_timetable(pool, member, query.service_date).await?;
        }
        if !known {
            return Ok(None);
        }
    }
    sort_and_cut(&mut rows, query, i64::from(query.limit) + EXTRA_ROWS);
    Ok(Some(rows))
}

/// Whether the station is on the day's timetable at all, as a calling point
/// or as a terminus (the `404` of an arrivals board with nothing to show).
async fn has_arrival_timetable(
    pool: &PgPool,
    station: &str,
    service_date: NaiveDate,
) -> anyhow::Result<bool> {
    if queries::schedule_destination_departures_has_station(pool, station, service_date).await? {
        return Ok(true);
    }
    let probe: Option<(i32,)> = sqlx::query_as(
        "SELECT 1 FROM schedule_destination_departures \
         WHERE service_date = $1 AND destination_crs = $2 LIMIT 1",
    )
    .bind(service_date)
    .bind(station)
    .fetch_optional(pool)
    .await?;
    Ok(probe.is_some())
}

/// A loop (circular or terminating-back) working, whose destination reads
/// oddly: on the departures board a train bound for the station itself, on
/// the arrivals board one whose origin is its destination.
fn is_loop(row: &BoardRow, kind: BoardKind) -> bool {
    match kind {
        BoardKind::Departures => row.destination_crs.eq_ignore_ascii_case(&row.station_crs),
        BoardKind::Arrivals => row
            .origin_crs
            .as_deref()
            .is_some_and(|origin| origin.eq_ignore_ascii_case(&row.destination_crs)),
    }
}

/// Which late trains keep their place when there is no room for all, first
/// to last. The order of the variants is the rule.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum LateRank {
    /// Expected at this minute of the board's clock: the soonest first.
    Expected(i64),
    /// Darwin's "delayed, time unknown": it has not gone. Nearly every such
    /// call also has a forecast, since passed, so this is asked before
    /// `Overdue`. From here on the latest booked comes first.
    Unknown(Reverse<i64>),
    /// Past its forecast with no report: here, or only just gone.
    Overdue(Reverse<i64>),
    /// Cancelled, or no live data.
    NoWord(Reverse<i64>),
}

impl LateRank {
    fn of(
        row: &BoardRow,
        status: LiveStatus,
        delayed_unknown: bool,
        board_date: NaiveDate,
    ) -> Self {
        let booked = Reverse(board_total(row, board_date));
        if let Some(expected) = status.expected_total {
            Self::Expected(board_minute(expected, row.service_date, board_date))
        } else if status.status == BoardStatus::Cancelled {
            Self::NoWord(booked)
        } else if delayed_unknown {
            Self::Unknown(booked)
        } else if status.overdue {
            Self::Overdue(booked)
        } else {
            Self::NoWord(booked)
        }
    }
}

/// The at most `limit` rows shown of those on the board, in its order:
/// `late` (booked before now) then `upcoming`, each in booked order.
///
/// Late trains stay until they leave, so they could fill the board. They
/// take at most half of it, rounded up, or what `upcoming` can't fill, and
/// [`LateRank`] says which. A single row is a late train's only when that
/// has an expected time (or nothing is upcoming).
fn share_rows(
    mut late: Vec<(LateRank, usize, LiveStatus)>,
    mut upcoming: Vec<(usize, LiveStatus)>,
    limit: usize,
) -> Vec<(usize, LiveStatus)> {
    late.sort_by_key(|&(rank, index, _)| (rank, index));
    let expected = late
        .first()
        .is_some_and(|(rank, ..)| matches!(rank, LateRank::Expected(_)));
    let share = if limit == 1 && !expected {
        0
    } else {
        limit.div_ceil(2)
    };
    late.truncate(share.max(limit.saturating_sub(upcoming.len())));
    late.sort_by_key(|&(_, index, _)| index);
    upcoming.truncate(limit - late.len());
    late.into_iter()
        .map(|(_, index, status)| (index, status))
        .chain(upcoming)
        .collect()
}

/// The board for `query`, or `None` when the station has no timetable data
/// for the day and is not a known station (a `404`): a known station with
/// nothing scheduled has an empty board.
#[expect(
    clippy::too_many_lines,
    reason = "one linear pipeline: read, match, resolve, cut, name"
)]
async fn build_board(
    pool: &PgPool,
    settings: &Settings,
    query: &BoardQuery<'_>,
) -> anyhow::Result<Option<StationBoardResponse>> {
    let station = queries::normalize_code(query.crs);
    let kind = query.kind;
    // A platform group's public CRS covers every member; a member's own
    // CRS (and any station in no group) is just itself.
    let members = query.groups.expand(&station);
    let rows = match kind {
        BoardKind::Departures => departure_rows(pool, query, &members).await?,
        BoardKind::Arrivals => arrival_rows(pool, query, &members).await?,
    };
    let mut rows = match rows {
        Some(rows) => rows,
        // No timetable rows on the date: a station that exists (closed for
        // engineering works, say) has an empty board; anything else is
        // not a station and has no board.
        None if station_board::station_is_known(pool, &station).await? => Vec::new(),
        None => return Ok(None),
    };

    // The read itself was cut: rows after the last one read may be on the
    // board too.
    let read_cap = usize::try_from(i64::from(query.limit) + EXTRA_ROWS).unwrap_or(usize::MAX);
    let read_cut = rows.len() >= read_cap;
    let tiplocs = station_board::tiplocs_for_crs(pool, &members).await?;
    rows.extend(late_rows(pool, query, &members, &tiplocs).await?);
    sort_and_cut(&mut rows, query, i64::MAX);

    let mut trains: Vec<(String, NaiveDate)> = rows
        .iter()
        .map(|row| (row.uid.clone(), row.service_date))
        .collect();
    trains.sort_unstable();
    trains.dedup();
    let darwin = station_board::darwin_calls_at(pool, &trains, &tiplocs).await?;
    let booked = station_board::booked_calls_at(pool, &trains, &tiplocs).await?;
    let modes = schedule_services::known_modes_for_pairs(pool, &trains)
        .await
        .unwrap_or_else(|err| {
            tracing::warn!(error = ?err, "could not read service modes");
            HashMap::new()
        });
    let live: Vec<Live<'_>> = rows
        .iter()
        .map(|row| {
            let key = (row.uid.clone(), row.service_date);
            Live {
                mode: modes
                    .get(&key)
                    .copied()
                    .or_else(|| ServiceMode::from_headcode(row.headcode.as_deref())),
                darwin: darwin.get(&key).and_then(|calls| {
                    station_board::pick_visit(calls, row.working, |c| {
                        station_board::darwin_minute(match kind {
                            BoardKind::Departures => &c.call.wtd,
                            BoardKind::Arrivals => &c.call.wta,
                        })
                    })
                }),
                booked: booked.get(&key).and_then(|calls| {
                    station_board::pick_visit(calls, row.working, |c| {
                        match kind {
                            BoardKind::Departures => c.booked_departure,
                            BoardKind::Arrivals => c.booked_arrival,
                        }
                        .map(minute_of)
                    })
                }),
            }
        })
        .collect();
    // The station's own LDBWS board is a departures board: nothing for
    // arrivals.
    let from_board = match kind {
        BoardKind::Departures => ldbws_platforms(pool, query, &rows, &live).await?,
        BoardKind::Arrivals => HashMap::new(),
    };

    // The rows still on the board, cut to `limit`: only these ask for a
    // prediction. `rows` is in booked order, so the late ones come first.
    let limit = usize::try_from(query.limit).unwrap_or(usize::MAX);
    let late_before = i64::from(board_window(query).0);
    let mut late: Vec<(LateRank, usize, LiveStatus)> = Vec::new();
    let mut upcoming: Vec<(usize, LiveStatus)> = Vec::new();
    for (index, (row, live)) in rows.iter().zip(&live).enumerate() {
        // On the row's own service date's clock: a train of the day before
        // counts its minutes from that day's midnight.
        let from = board_depart_from(row.service_date, query.today, query.now.time());
        let from = u32::try_from(from).unwrap_or(0);
        let Some(status) = station_board::on_board(live.darwin, kind, row.shown_total, from) else {
            continue;
        };
        if board_total(row, query.service_date) < late_before {
            let unknown = live
                .darwin
                .is_some_and(|call| call.times(kind).delayed_unknown);
            let rank = LateRank::of(row, status, unknown, query.service_date);
            late.push((rank, index, status));
        } else {
            upcoming.push((index, status));
            if upcoming.len() > limit {
                // One more than can be shown: `hasMore` needs no others.
                break;
            }
        }
    }
    let has_more = read_cut || late.len() + upcoming.len() > limit;
    let on_board = share_rows(late, upcoming, limit);
    // Predictions from the inbound working, for the departures with no
    // platform of their own (a hidden one included). An arrival's platform
    // is where it arrives, so the arrivals board has none.
    let needs_prediction: Vec<(String, NaiveDate)> = match kind {
        BoardKind::Departures => on_board
            .iter()
            .filter(|&&(i, _)| {
                !live[i].is_bus_or_ferry()
                    && !from_board.contains_key(&i)
                    && has_no_public_platform(live[i].darwin)
            })
            .map(|&(i, _)| (rows[i].uid.clone(), rows[i].service_date))
            .collect(),
        BoardKind::Arrivals => Vec::new(),
    };
    let inbound = station_board::inbound_platforms(
        pool,
        query.groups,
        &station,
        &needs_prediction,
        &tiplocs,
        settings.darwin_turnaround,
    )
    .await?;

    let mut kept: Vec<(usize, StationBoardDepartureJson)> = Vec::new();
    for (index, status) in on_board {
        let (row, live) = (&rows[index], &live[index]);
        // A bus or ferry leaves from no platform, whatever a source says.
        let resolved = if live.is_bus_or_ferry() {
            ResolvedPlatform::without(BoardPlatformStatus::None)
        } else {
            station_board::resolve_platform(
                live.darwin.map(|call| call.platform_view_on(kind)),
                from_board.get(&index).map(String::as_str),
                inbound
                    .get(&(row.uid.clone(), row.service_date))
                    .map(String::as_str),
                live.booked.and_then(|c| c.platform.as_deref()),
                // By the station the call is at, so a row reads the same on its
                // group's board and on its own member's.
                settings.no_booked_platform(&row.station_crs),
            )
        };
        let platform_confidence = station_board_confidence::platform_confidence(
            &resolved,
            live.booked.and_then(|c| c.platform.as_deref()),
            row.operator.as_deref(),
            &row.station_crs,
            &settings.confidence,
        );
        let expected = status.expected_total.map(clock);
        let is_cancelled = status.status == BoardStatus::Cancelled;
        kept.push((
            index,
            StationBoardDepartureJson {
                uid: row.uid.clone(),
                service_date: row.service_date.to_string(),
                scheduled: row.shown.clone(),
                day_offset: row.day_offset,
                station_crs: row.station_crs.clone(),
                station_label: None,
                expected_day_offset: expected.as_ref().map(|(_, day)| *day),
                expected: expected.map(|(text, _)| text),
                destination_crs: Some(row.destination_crs.clone())
                    .filter(|crs| queries::is_bookable_crs(crs)),
                destination_name: None,
                via: None,
                operator: row.operator.clone(),
                operator_name: None,
                headcode: row.headcode.clone(),
                platform: resolved.platform,
                platform_status: resolved.status,
                platform_basis: resolved.basis,
                platform_confidence,
                status: status.status,
                delay_minutes: delay_minutes(row, &status),
                overdue: status.overdue,
                is_cancelled,
                cancel_reason: live
                    .darwin
                    .filter(|_| is_cancelled)
                    .and_then(|call| call.cancel_reason.as_deref())
                    .and_then(train_reasons::reason_text)
                    .map(str::to_string),
                service: OptionalServiceModeFields(live.mode.map(ServiceModeFields)),
            },
        ));
    }

    // The loop (circular) workings among the rows kept: one batched read of
    // their calling patterns.
    let loop_trains: Vec<(String, NaiveDate, String)> = kept
        .iter()
        .map(|(i, _)| &rows[*i])
        .filter(|row| is_loop(row, kind))
        .map(|row| {
            (
                row.uid.clone(),
                row.service_date,
                row.destination_crs.clone(),
            )
        })
        .collect();
    let vias = station_board::loop_vias(pool, &loop_trains).await?;
    let mut codes: Vec<String> = vec![station.clone()];
    codes.extend(kept.iter().map(|(i, _)| rows[*i].destination_crs.clone()));
    codes.extend(vias.values().cloned());
    codes.extend(kept.iter().filter_map(|(i, _)| rows[*i].origin_crs.clone()));
    // A group's member rows are named after the member's own name
    // ("Eurostar", "Crossrail platforms"): one read of the members' CORPUS
    // names, only when the board has such rows.
    let member_codes: Vec<String> = {
        let mut seen: Vec<String> = kept
            .iter()
            .map(|(i, _)| rows[*i].station_crs.clone())
            .filter(|crs| !crs.eq_ignore_ascii_case(&station))
            .collect();
        seen.sort_unstable();
        seen.dedup();
        seen
    };
    codes.extend(member_codes.iter().cloned());
    let names = queries::station_names_for_crs_batch(pool, &codes).await?;
    let labels = if member_codes.is_empty() {
        HashMap::new()
    } else {
        crs_groups::member_labels(pool, query.groups, &member_codes, &names).await?
    };
    let mut operators: Vec<String> = kept
        .iter()
        .filter_map(|(_, d)| d.operator.clone())
        .collect();
    operators.sort_unstable();
    operators.dedup();
    let operator_names = journey_alternatives::operator_names(pool, &operators).await;
    let finished: Vec<(usize, StationBoardDepartureJson)> = kept
        .into_iter()
        .map(|(index, mut departure)| {
            departure.destination_name = names
                .get(&rows[index].destination_crs.to_uppercase())
                .cloned();
            departure.via = vias
                .get(&(rows[index].uid.clone(), rows[index].service_date))
                .and_then(|crs| names.get(&crs.to_uppercase()))
                .cloned();
            departure.operator_name = departure
                .operator
                .as_ref()
                .and_then(|code| operator_names.get(code))
                .cloned();
            departure.station_label = labels.get(&rows[index].station_crs).cloned();
            (index, departure)
        })
        .collect();
    let (departures, arrivals) = match kind {
        BoardKind::Departures => (finished.into_iter().map(|(_, row)| row).collect(), None),
        BoardKind::Arrivals => (
            Vec::new(),
            Some(
                finished
                    .into_iter()
                    .map(|(index, row)| {
                        let origin = rows[index].origin_crs.clone();
                        StationBoardArrivalJson::new(
                            row,
                            origin.clone().filter(|crs| queries::is_bookable_crs(crs)),
                            origin.and_then(|crs| names.get(&crs.to_uppercase()).cloned()),
                            rows[index].terminates,
                        )
                    })
                    .collect(),
            ),
        ),
    };
    Ok(Some(StationBoardResponse {
        crs: station.clone(),
        name: names.get(&station).cloned(),
        parent_crs: query
            .groups
            .group_of(&station)
            .filter(|parent| *parent != station)
            .map(str::to_string),
        service_date: query.service_date.to_string(),
        generated_at: query
            .now
            .to_utc()
            .to_rfc3339_opts(chrono::SecondsFormat::Secs, true),
        board: kind,
        departures,
        arrivals,
        has_more,
        live_data_available: true,
        live_data_as_of: None,
        attribution: vec![TransitAttribution {
            licence: RDM_LICENCE.to_string(),
            text: NATIONAL_RAIL_CREDIT.to_string(),
        }],
    }))
}

impl StationBoardArrivalJson {
    /// An arrivals row from the fields it shares with a departures row.
    fn new(
        row: StationBoardDepartureJson,
        origin_crs: Option<String>,
        origin_name: Option<String>,
        terminates: bool,
    ) -> Self {
        Self {
            uid: row.uid,
            service_date: row.service_date,
            scheduled: row.scheduled,
            day_offset: row.day_offset,
            station_crs: row.station_crs,
            station_label: row.station_label,
            expected: row.expected,
            expected_day_offset: row.expected_day_offset,
            origin_crs,
            origin_name,
            destination_crs: row.destination_crs,
            destination_name: row.destination_name,
            via: row.via,
            terminates,
            operator: row.operator,
            operator_name: row.operator_name,
            headcode: row.headcode,
            platform: row.platform,
            platform_status: row.platform_status,
            platform_basis: row.platform_basis,
            platform_confidence: row.platform_confidence,
            status: row.status,
            delay_minutes: row.delay_minutes,
            overdue: row.overdue,
            is_cancelled: row.is_cancelled,
            cancel_reason: row.cancel_reason,
            service: row.service,
        }
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn the_limit_defaults_clamps_and_rejects_nonsense() {
        assert_eq!(parse_limit(None).unwrap(), DEFAULT_LIMIT);
        assert_eq!(parse_limit(Some(" ")).unwrap(), DEFAULT_LIMIT);
        assert_eq!(parse_limit(Some("1")).unwrap(), 1);
        assert_eq!(parse_limit(Some("30")).unwrap(), 30);
        assert_eq!(parse_limit(Some("500")).unwrap(), MAX_LIMIT);
        for bad in ["0", "-1", "ten", "1.5"] {
            assert_eq!(
                parse_limit(Some(bad)).unwrap_err().0,
                StatusCode::BAD_REQUEST
            );
        }
    }

    #[test]
    fn rows_of_two_service_dates_order_on_one_clock() {
        let today = NaiveDate::from_ymd_opt(2099, 11, 5).unwrap();
        let mut yesterdays = parse_row(&row(Some("00:30:00"), 0), "ZBA").unwrap();
        yesterdays.day_offset = 1;
        yesterdays.shown_total = 1470;
        yesterdays.service_date = today.pred_opt().unwrap();
        let mut todays = parse_row(&row(Some("00:40:00"), 0), "ZBA").unwrap();
        todays.shown_total = 40;
        todays.service_date = today;
        assert_eq!(board_total(&yesterdays, today), 30);
        assert_eq!(board_total(&todays, today), 40);
    }

    #[test]
    fn a_clock_time_past_midnight_carries_a_day() {
        assert_eq!(clock(605), ("10:05".to_string(), 0));
        assert_eq!(clock(1440 + 34), ("00:34".to_string(), 1));
    }

    fn row(public: Option<&str>, day_offset: u64) -> Value {
        json!({
            "uid": "A00001",
            "service_date": "2099-11-04",
            "scheduled": "23:59:30",
            "public_departure": public,
            "day_offset": day_offset,
            "destination_crs": "BRI",
            "operator_atoc": "GW",
            "headcode": "1A23",
        })
    }

    #[test]
    fn a_row_is_shown_at_its_public_time_with_that_times_day() {
        let parsed = parse_row(&row(Some("00:00:00"), 0), "ZBA").unwrap();
        assert_eq!(parsed.shown, "00:00");
        assert_eq!(
            parsed.day_offset, 1,
            "23:59H working, 00:00 public: next day"
        );
        assert_eq!(parsed.shown_total, 1440);
        let working = parse_row(&row(None, 0), "ZBA").unwrap();
        assert_eq!(working.shown, "23:59");
        assert_eq!(working.shown_total, 23 * 60 + 59);
        assert_eq!(working.headcode.as_deref(), Some("1A23"));
    }

    #[test]
    fn a_row_without_a_uid_or_time_is_skipped() {
        let mut no_uid = row(None, 0);
        no_uid.as_object_mut().unwrap().remove("uid");
        assert!(parse_row(&no_uid, "ZBA").is_none());
        let mut no_time = row(None, 0);
        no_time.as_object_mut().unwrap().remove("scheduled");
        assert!(parse_row(&no_time, "ZBA").is_none());
    }

    #[test]
    fn a_board_row_is_for_today_by_its_calendar_day() {
        let today = NaiveDate::from_ymd_opt(2099, 11, 5).unwrap();
        let mut after_midnight = parse_row(&row(Some("00:30:00"), 0), "ZBA").unwrap();
        after_midnight.day_offset = 1;
        after_midnight.service_date = today.pred_opt().unwrap();
        assert!(is_today(&after_midnight, today));
        after_midnight.service_date = today;
        assert!(!is_today(&after_midnight, today), "that is tomorrow");
    }

    /// Late rows are a digit (expected, the lowest soonest), `u` (delayed,
    /// time unknown), `o` (overdue) or `n` (cancelled, or no live data);
    /// upcoming ones are `U`. The rows shown are given by index.
    #[test]
    fn late_and_upcoming_rows_share_the_limit() {
        let status = LiveStatus {
            status: BoardStatus::Delayed,
            delay_minutes: None,
            expected_total: None,
            overdue: false,
        };
        let shown = |board: &str, limit: usize| -> Vec<usize> {
            let mut late = Vec::new();
            let mut upcoming = Vec::new();
            for (index, row) in board.chars().enumerate() {
                let booked = Reverse(i64::try_from(index).unwrap());
                let rank = match row {
                    'U' => {
                        upcoming.push((index, status));
                        continue;
                    }
                    'u' => LateRank::Unknown(booked),
                    'o' => LateRank::Overdue(booked),
                    'n' => LateRank::NoWord(booked),
                    digit => LateRank::Expected(digit.to_digit(10).unwrap().into()),
                };
                late.push((rank, index, status));
            }
            share_rows(late, upcoming, limit)
                .into_iter()
                .map(|(index, _)| index)
                .collect()
        };
        for (board, limit, rows) in [
            // Half each, rounded up for the late ones; the soonest are kept,
            // in booked order.
            ("15324UUUUU", 4, &[0, 3, 5, 6][..]),
            ("15324UUUUU", 5, &[0, 2, 3, 5, 6]),
            ("1UUUUU", 4, &[0, 1, 2, 3]),
            // Either fills what the other can't.
            ("15324U", 4, &[0, 2, 3, 5]),
            ("15324", 4, &[0, 2, 3, 4]),
            ("UUUUU", 4, &[0, 1, 2, 3]),
            ("12UU", 8, &[0, 1, 2, 3]),
            ("", 8, &[]),
            // By rank, then the latest booked.
            ("9uonUUUU", 2, &[0, 4]),
            ("9uonUUUU", 4, &[0, 1, 4, 5]),
            ("n9ouUUUU", 6, &[1, 2, 3, 4, 5, 6]),
            ("nnoouuUUUU", 6, &[3, 4, 5, 6, 7, 8]),
            ("nnnUUUU", 4, &[1, 2, 3, 4]),
            // A single row.
            ("21UU", 1, &[1]),
            ("uonUU", 1, &[3]),
            ("nou", 1, &[2]),
        ] {
            assert_eq!(shown(board, limit), rows, "{board} {limit}");
        }
    }

    #[test]
    fn a_late_trains_rank_is_by_what_darwin_says() {
        let day = NaiveDate::from_ymd_opt(2099, 11, 5).unwrap();
        let mut value = row(Some("23:30:00"), 0);
        value["service_date"] = Value::from("2099-11-04");
        let row = parse_row(&value, "ZGA").unwrap();
        let held = LiveStatus {
            status: BoardStatus::Delayed,
            delay_minutes: None,
            expected_total: None,
            overdue: false,
        };
        let overdue = LiveStatus {
            overdue: true,
            ..held
        };
        let booked = Reverse(-30);
        for (status, delayed_unknown, rank) in [
            // 01:05 the next day, on the board's clock.
            (
                LiveStatus {
                    expected_total: Some(1505),
                    ..held
                },
                true,
                LateRank::Expected(65),
            ),
            (held, true, LateRank::Unknown(booked)),
            (overdue, true, LateRank::Unknown(booked)),
            (overdue, false, LateRank::Overdue(booked)),
            (
                LiveStatus {
                    status: BoardStatus::Cancelled,
                    ..held
                },
                true,
                LateRank::NoWord(booked),
            ),
            (
                LiveStatus {
                    status: BoardStatus::Booked,
                    ..held
                },
                false,
                LateRank::NoWord(booked),
            ),
        ] {
            assert_eq!(
                LateRank::of(&row, status, delayed_unknown, day),
                rank,
                "{status:?} {delayed_unknown}"
            );
        }
    }

    /// The members' rows of a group's board merge on one clock, each keeping
    /// the station it is at, and a call is never on the board twice.
    #[test]
    fn the_members_rows_merge_in_order_with_no_call_twice() {
        let day = NaiveDate::from_ymd_opt(2099, 11, 4).unwrap();
        let groups = StationGroups::default();
        let now = day
            .and_hms_opt(10, 0, 0)
            .unwrap()
            .and_local_timezone(chrono::FixedOffset::east_opt(0).unwrap())
            .unwrap();
        let query = BoardQuery {
            crs: "ZGA",
            service_date: day,
            today: day,
            now,
            limit: 8,
            operators: None,
            kind: BoardKind::Departures,
            groups: &groups,
        };
        let at = |uid: &str, time: &str, station: &str| {
            let mut value = row(Some(&format!("{time}:00")), 0);
            value["uid"] = Value::from(uid);
            parse_row(&value, station).unwrap()
        };
        let mut rows = vec![
            at("ZG0001", "10:05", "ZGA"),
            at("ZG0002", "10:03", "ZGB"),
            at("ZG0001", "10:05", "ZGA"),
            // Another call of the same train, at another member.
            at("ZG0001", "10:05", "ZGB"),
            at("ZG0003", "10:04", "ZGC"),
        ];
        sort_and_cut(&mut rows, &query, 4);
        let order: Vec<(&str, &str)> = rows
            .iter()
            .map(|r| (r.uid.as_str(), r.station_crs.as_str()))
            .collect();
        assert_eq!(
            order,
            [
                ("ZG0002", "ZGB"),
                ("ZG0003", "ZGC"),
                ("ZG0001", "ZGA"),
                ("ZG0001", "ZGB"),
            ]
        );
    }

    fn schedule_row(
        uid: &str,
        origin: Option<&str>,
        destination: &str,
        working_arrival: Option<&str>,
        public_arrival: Option<&str>,
    ) -> ScheduleRow {
        let at = |raw: &str| NaiveTime::parse_from_str(raw, "%H:%M:%S").unwrap();
        ScheduleRow {
            train_uid: uid.to_string(),
            origin_crs: "ZBA".to_string(),
            destination_crs: destination.to_string(),
            true_origin_crs: origin.map(str::to_string),
            scheduled: at("10:06:00"),
            day_offset: 0,
            public_departure: Some(at("10:06:00")),
            calling_point_arrival: working_arrival.map(at),
            public_calling_point_arrival: public_arrival.map(at),
            destination_arrival: working_arrival.map(at),
            destination_arrival_day_offset: 0,
            public_destination_arrival: public_arrival.map(at),
            operator_atoc: Some("ZQ".to_string()),
            headcode: Some("1A23".to_string()),
        }
    }

    #[test]
    fn the_board_parameter_defaults_to_departures_and_rejects_anything_else() {
        assert_eq!(parse_board(None).unwrap(), BoardKind::Departures);
        assert_eq!(parse_board(Some(" ")).unwrap(), BoardKind::Departures);
        assert_eq!(
            parse_board(Some("departures")).unwrap(),
            BoardKind::Departures
        );
        assert_eq!(parse_board(Some("Arrivals")).unwrap(), BoardKind::Arrivals);
        for bad in ["bogus", "arrival", "both", "1"] {
            assert_eq!(
                parse_board(Some(bad)).unwrap_err().0,
                StatusCode::BAD_REQUEST,
                "{bad}"
            );
        }
    }

    #[test]
    fn a_call_is_an_arrival_at_its_public_arrival_and_keeps_its_origin() {
        let day = NaiveDate::from_ymd_opt(2099, 11, 4).unwrap();
        let raw = schedule_row(
            "A00001",
            Some("ZQO"),
            "ZQT",
            Some("10:04:30"),
            Some("10:04:00"),
        );
        let row = arrival_row(&raw, day, false).unwrap();
        assert_eq!(row.shown, "10:04");
        assert_eq!(row.shown_total, 10 * 60 + 4);
        assert_eq!(row.working, NaiveTime::from_hms_opt(10, 4, 30).unwrap());
        assert_eq!(row.origin_crs.as_deref(), Some("ZQO"));
        assert_eq!(row.destination_crs, "ZQT");
        assert!(!row.terminates);
    }

    #[test]
    fn a_service_that_only_starts_here_is_not_an_arrival() {
        // The train's own origin row: a departure, no arrival of either kind.
        let day = NaiveDate::from_ymd_opt(2099, 11, 4).unwrap();
        let raw = schedule_row("A00002", Some("ZBA"), "ZQT", None, None);
        assert!(arrival_row(&raw, day, false).is_none());
    }

    #[test]
    fn a_terminating_service_is_an_arrival_at_its_destination_arrival() {
        let day = NaiveDate::from_ymd_opt(2099, 11, 4).unwrap();
        let mut raw = schedule_row("A00003", Some("ZQO"), "ZBA", Some("23:58:00"), None);
        raw.destination_arrival_day_offset = 0;
        let row = arrival_row(&raw, day, true).unwrap();
        assert!(row.terminates);
        assert_eq!(row.destination_crs, "ZBA");
        assert_eq!(row.shown_total, 23 * 60 + 58);
        // Arriving after midnight carries the day.
        raw.destination_arrival = NaiveTime::from_hms_opt(0, 20, 0);
        raw.destination_arrival_day_offset = 1;
        raw.public_destination_arrival = None;
        let late = arrival_row(&raw, day, true).unwrap();
        assert_eq!(late.day_offset, 1);
        assert_eq!(late.shown, "00:20");
        assert_eq!(late.shown_total, 1440 + 20);
    }

    fn call(forecast: Option<&str>, actual: Option<&str>) -> BoardCall {
        BoardCall {
            uid: "A00001".to_string(),
            ssd: NaiveDate::from_ymd_opt(2099, 11, 4).unwrap(),
            cancel_reason: None,
            call: ds_store::darwin::DarwinCall {
                tiploc: "ZBATIP".to_string(),
                wta: "10:04".to_string(),
                wtd: "10:06".to_string(),
                wtp: String::new(),
                planned_platform: None,
                is_cancelled: false,
                platform: Some("4".to_string()),
                platform_confirmed: true,
                platform_suppressed: false,
                platform_cis_suppressed: false,
                platform_basis: None,
                arrival_et: forecast.map(str::to_string),
                departure_et: Some("11:11".to_string()),
                updated_at: chrono::Utc::now(),
            },
            departure_at: Some("11:12".to_string()),
            departure_delayed: true,
            arrival_at: actual.map(str::to_string),
            arrival_delayed: false,
            is_suppressed: false,
            terminates_here: false,
            seen_later: false,
            deactivated: false,
        }
    }

    #[test]
    fn the_arrivals_board_reads_the_arrival_fields_not_the_departure_ones() {
        // The departure fields say 11:11 / 11:12, delayed unknown: ignored.
        let forecast = call(Some("10:09"), None);
        let times = forecast.times(BoardKind::Arrivals);
        assert_eq!(times.expected_minute, Some(10 * 60 + 9));
        assert!(!times.gone);
        assert!(!times.delayed_unknown);
        let status = station_board::live_status(Some(times), 10 * 60 + 4);
        assert_eq!(status.status, BoardStatus::Delayed);
        assert_eq!(status.delay_minutes, Some(5));
        // The same call's departures view is the departure's.
        let departing = forecast.times(BoardKind::Departures);
        assert_eq!(departing.expected_minute, Some(11 * 60 + 12));
        assert!(departing.gone);
    }

    #[test]
    fn an_actual_arrival_is_gone_and_wins_over_the_forecast() {
        let arrived = call(Some("10:09"), Some("10:03")).times(BoardKind::Arrivals);
        assert!(arrived.gone);
        assert_eq!(arrived.expected_minute, Some(10 * 60 + 3));
        let status = station_board::live_status(Some(arrived), 10 * 60 + 4);
        assert_eq!(status.status, BoardStatus::OnTime);
        // No arrival data at all: booked, never onTime.
        let silent = call(None, None).times(BoardKind::Arrivals);
        assert_eq!(
            station_board::live_status(Some(silent), 604).status,
            BoardStatus::Booked
        );
        // Darwin's "delayed, time unknown" for the arrival.
        let mut unknown = call(None, None);
        unknown.arrival_delayed = true;
        assert_eq!(
            station_board::live_status(Some(unknown.times(BoardKind::Arrivals)), 604).status,
            BoardStatus::Delayed
        );
    }

    #[test]
    fn a_call_the_service_ends_at_is_cancelled_as_a_departure_only() {
        let mut ends = call(Some("10:04"), None);
        ends.terminates_here = true;
        let departing = ends.times(BoardKind::Departures);
        assert!(departing.cancelled);
        assert_eq!(
            station_board::live_status(Some(departing), 606).status,
            BoardStatus::Cancelled
        );
        let resolved = station_board::resolve_platform(
            Some(ends.platform_view_on(BoardKind::Departures)),
            None,
            None,
            Some("1"),
            false,
        );
        assert_eq!(resolved.platform, None);
        // The train does arrive.
        assert!(!ends.times(BoardKind::Arrivals).cancelled);
        assert_eq!(
            ends.platform_view_on(BoardKind::Arrivals).platform,
            Some("4")
        );
    }

    #[test]
    fn a_cancelled_call_is_cancelled_on_the_arrivals_board() {
        let mut cancelled = call(Some("10:04"), None);
        cancelled.call.is_cancelled = true;
        let status = station_board::live_status(Some(cancelled.times(BoardKind::Arrivals)), 604);
        assert_eq!(status.status, BoardStatus::Cancelled);
        let resolved = station_board::resolve_platform(
            Some(cancelled.platform_view()),
            None,
            None,
            Some("1"),
            false,
        );
        assert_eq!(
            (resolved.platform, resolved.status),
            (None, BoardPlatformStatus::None)
        );
    }

    #[test]
    fn the_arrivals_platform_follows_the_departures_precedence() {
        let resolve = |darwin: Option<&BoardCall>, booked, listed| {
            let resolved = station_board::resolve_platform(
                darwin.map(BoardCall::platform_view),
                None,
                None,
                booked,
                listed,
            );
            (resolved.platform, resolved.status, resolved.basis)
        };
        // Darwin's public platform first.
        let live = call(Some("10:04"), None);
        assert_eq!(
            resolve(Some(&live), Some("1"), true),
            (Some("4".to_string()), BoardPlatformStatus::Confirmed, None)
        );
        // Hidden: the timetable's platform as a prediction, never Darwin's.
        let mut hidden = call(Some("10:04"), None);
        hidden.call.platform_suppressed = true;
        assert_eq!(
            resolve(Some(&hidden), Some("1"), false),
            (
                Some("1".to_string()),
                BoardPlatformStatus::Likely,
                Some(BoardPlatformBasis::Booked)
            )
        );
        assert_eq!(
            resolve(Some(&hidden), None, false),
            (None, BoardPlatformStatus::ToBeAnnounced, None)
        );
        // No Darwin: booked, or a prediction at a listed station.
        assert_eq!(
            resolve(None, Some("1"), false),
            (Some("1".to_string()), BoardPlatformStatus::Booked, None)
        );
        assert_eq!(
            resolve(None, Some("1"), true),
            (
                Some("1".to_string()),
                BoardPlatformStatus::Likely,
                Some(BoardPlatformBasis::Booked)
            )
        );
    }
}

/// The route against real rows. `#[sqlx::test]` modules run in the
/// superuser pass only (`SQLX_TEST_SKIPS` in scripts/db-tests.py).
#[cfg(test)]
mod db_tests {
    use axum::body::Body;
    use axum::http::Request;
    use chrono::{TimeZone, Utc};
    use serde_json::Value;
    use sqlx::PgPool;
    use tower::ServiceExt;

    use super::*;
    use crate::data::station_board::{DARWIN_SQL, TIPLOCS_SQL};

    const DATE: &str = "2099-11-04";
    const CRS: &str = "ZBA";
    const TIPLOC: &str = "ZBATIP";

    fn date(raw: &str) -> NaiveDate {
        NaiveDate::parse_from_str(raw, "%Y-%m-%d").unwrap()
    }

    fn time(raw: &str) -> NaiveTime {
        NaiveTime::parse_from_str(raw, "%H:%M:%S").unwrap()
    }

    /// 10:00 London on 2099-11-04 (GMT).
    fn ten_oclock() -> chrono::DateTime<Utc> {
        Utc.with_ymd_and_hms(2099, 11, 4, 10, 0, 0).unwrap()
    }

    fn enabled(no_booked: &[&str]) -> Settings {
        Settings {
            enabled: true,
            no_booked_platform_crs: no_booked.iter().map(|c| (*c).to_string()).collect(),
            ..Settings::default()
        }
    }

    fn router(pool: PgPool, settings: Settings) -> axum::Router {
        router_with(settings).with_state(crate::test_support::inert_app(pool))
    }

    async fn get(router: &axum::Router, uri: &str) -> (StatusCode, HeaderMap, String) {
        let response = router
            .clone()
            .oneshot(Request::builder().uri(uri).body(Body::empty()).unwrap())
            .await
            .unwrap();
        let status = response.status();
        let headers = response.headers().clone();
        let body = axum::body::to_bytes(response.into_body(), 1 << 20)
            .await
            .unwrap();
        (status, headers, String::from_utf8(body.to_vec()).unwrap())
    }

    async fn board(router: &axum::Router, uri: &str) -> (Value, String) {
        let (status, _, body) = get(router, uri).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        (serde_json::from_str(&body).unwrap(), body)
    }

    fn row<'a>(board: &'a Value, uid: &str) -> &'a Value {
        board["departures"]
            .as_array()
            .unwrap()
            .iter()
            .find(|d| d["uid"] == uid)
            .unwrap_or_else(|| panic!("{uid} is not on the board: {board}"))
    }

    fn uids(board: &Value) -> Vec<&str> {
        board["departures"]
            .as_array()
            .unwrap()
            .iter()
            .map(|d| d["uid"].as_str().unwrap())
            .collect()
    }

    /// One timetable departure from [`CRS`] to `ZBB`, with the CIF calling
    /// point (and its booked platform) at [`TIPLOC`].
    async fn timetable(
        pool: &PgPool,
        service_date: &str,
        uid: &str,
        working: &str,
        day_offset: i16,
        headcode: Option<&str>,
        booked_platform: Option<&str>,
    ) {
        sqlx::query(
            "INSERT INTO schedule_destination_departures \
                (service_date, destination_crs, scheduled, train_uid, origin_crs, \
                 day_offset, public_departure, operator_atoc, headcode) \
             VALUES ($1, 'ZBB', $2, $3, $4, $5, $2, 'ZQ', $6)",
        )
        .bind(date(service_date))
        .bind(time(working))
        .bind(uid)
        .bind(CRS)
        .bind(day_offset)
        .bind(headcode)
        .execute(pool)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO schedule_calling_points_full \
                (service_date, uid, seq, tiploc, kind, booked_departure, day_offset, platform) \
             VALUES ($1, $2, 1, $3, 'origin', $4, $5, $6)",
        )
        .bind(date(service_date))
        .bind(uid)
        .bind(TIPLOC)
        .bind(time(working))
        .bind(day_offset)
        .bind(booked_platform)
        .execute(pool)
        .await
        .unwrap();
    }

    /// One Push Port location at [`TIPLOC`].
    #[derive(Default)]
    #[expect(
        clippy::struct_excessive_bools,
        reason = "one flag per column of the fixture row"
    )]
    struct Darwin<'a> {
        platform: Option<&'a str>,
        confirmed: bool,
        platform_suppressed: bool,
        cis_suppressed: bool,
        location_suppressed: bool,
        forecast: Option<&'a str>,
        actual: Option<&'a str>,
        cancelled: bool,
        delayed: bool,
        cancel_reason: Option<&'a str>,
        /// The arrival forecast and actual (`arrival_et`, `arrival_at`).
        arrival_forecast: Option<&'a str>,
        arrival_actual: Option<&'a str>,
        arrival_delayed: bool,
        /// The working arrival (`wta`); `""` when the call has none.
        wta: &'a str,
    }

    async fn darwin(pool: &PgPool, service_date: &str, uid: &str, wtd: &str, call: Darwin<'_>) {
        let rid = format!("{service_date}-{uid}");
        sqlx::query(
            "INSERT INTO darwin_services (rid, uid, ssd, cancel_reason, message_ts) \
             VALUES ($1, $2, $3, $4, now())",
        )
        .bind(&rid)
        .bind(uid)
        .bind(date(service_date))
        .bind(call.cancel_reason)
        .execute(pool)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO darwin_calls \
                (rid, tiploc, wtd, ssd, is_cancelled, platform, platform_confirmed, \
                 platform_suppressed, platform_cis_suppressed, is_suppressed, departure_et, \
                 departure_at, departure_delayed, arrival_et, arrival_at, arrival_delayed, wta, pta, ptd) \
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14, $15, $16, $17, \
                     NULLIF(LEFT($17, 5), ''), NULLIF(LEFT($3, 5), ''))",
        )
        .bind(&rid)
        .bind(TIPLOC)
        .bind(wtd)
        .bind(date(service_date))
        .bind(call.cancelled)
        .bind(call.platform)
        .bind(call.confirmed)
        .bind(call.platform_suppressed)
        .bind(call.cis_suppressed)
        .bind(call.location_suppressed)
        .bind(call.forecast)
        .bind(call.actual)
        .bind(call.delayed)
        .bind(call.arrival_forecast)
        .bind(call.arrival_actual)
        .bind(call.arrival_delayed)
        .bind(call.wta)
        .execute(pool)
        .await
        .unwrap();
    }

    async fn station(pool: &PgPool) {
        sqlx::query(
            "INSERT INTO tiploc_crs (tiploc, crs, station_name, stanox, source_sequence) \
             VALUES ($1, $2, 'Zed Bay', '99901', 1) ON CONFLICT DO NOTHING",
        )
        .bind(TIPLOC)
        .bind(CRS)
        .execute(pool)
        .await
        .unwrap();
    }

    /// The scenario the precedence tests share, all departing [`CRS`] on
    /// [`DATE`] with the clock at 10:00.
    #[expect(
        clippy::too_many_lines,
        reason = "test code: one fixture per outcome, read top to bottom"
    )]
    async fn seed_board(pool: &PgPool) {
        station(pool).await;
        // Gone: left at 09:56.
        timetable(pool, DATE, "ZB0010", "09:55:00", 0, None, Some("1")).await;
        darwin(
            pool,
            DATE,
            "ZB0010",
            "09:55",
            Darwin {
                platform: Some("1"),
                actual: Some("09:56"),
                ..Darwin::default()
            },
        )
        .await;
        // Booked 09:50, forecast 10:03: still on the board, 13 late.
        timetable(pool, DATE, "ZB0011", "09:50:00", 0, None, None).await;
        darwin(
            pool,
            DATE,
            "ZB0011",
            "09:50",
            Darwin {
                platform: Some("2"),
                forecast: Some("10:03"),
                ..Darwin::default()
            },
        )
        .await;
        // Confirmed, on time.
        timetable(pool, DATE, "ZB0001", "10:05:00", 0, None, Some("9")).await;
        darwin(
            pool,
            DATE,
            "ZB0001",
            "10:05",
            Darwin {
                platform: Some("4"),
                confirmed: true,
                forecast: Some("10:05"),
                ..Darwin::default()
            },
        )
        .await;
        // Expected, 4 late.
        timetable(pool, DATE, "ZB0002", "10:10:00", 0, None, Some("9")).await;
        darwin(
            pool,
            DATE,
            "ZB0002",
            "10:10",
            Darwin {
                platform: Some("5"),
                forecast: Some("10:14"),
                ..Darwin::default()
            },
        )
        .await;
        // Darwin hides its platform; the timetable says 3B.
        timetable(pool, DATE, "ZB0003", "10:15:00", 0, None, Some("3B")).await;
        darwin(
            pool,
            DATE,
            "ZB0003",
            "10:15",
            Darwin {
                platform: Some("9Z"),
                platform_suppressed: true,
                forecast: Some("10:15"),
                ..Darwin::default()
            },
        )
        .await;
        // The station's own system hides it.
        timetable(pool, DATE, "ZB0004", "10:20:00", 0, None, Some("3C")).await;
        darwin(
            pool,
            DATE,
            "ZB0004",
            "10:20",
            Darwin {
                platform: Some("9Y"),
                confirmed: true,
                cis_suppressed: true,
                ..Darwin::default()
            },
        )
        .await;
        // No Darwin at all: the booked platform.
        timetable(pool, DATE, "ZB0005", "10:25:00", 0, Some("1Z05"), Some("6")).await;
        // No Darwin, no booked platform.
        timetable(pool, DATE, "ZB0006", "10:30:00", 0, None, None).await;
        // Cancelled.
        timetable(pool, DATE, "ZB0007", "10:35:00", 0, None, Some("8")).await;
        darwin(
            pool,
            DATE,
            "ZB0007",
            "10:35",
            Darwin {
                platform: Some("8"),
                cancelled: true,
                cancel_reason: Some("100"),
                ..Darwin::default()
            },
        )
        .await;
        // Darwin has the call but no platform and no forecast.
        timetable(pool, DATE, "ZB0008", "10:40:00", 0, None, Some("7")).await;
        darwin(pool, DATE, "ZB0008", "10:40", Darwin::default()).await;
        // Delayed, time unknown.
        timetable(pool, DATE, "ZB0009", "10:45:00", 0, None, None).await;
        darwin(
            pool,
            DATE,
            "ZB0009",
            "10:45",
            Darwin {
                delayed: true,
                ..Darwin::default()
            },
        )
        .await;
    }

    #[sqlx::test(migrator = "ds_store::migrate::MIGRATOR")]
    #[ignore = "needs DATABASE_URL (a role that can create databases)"]
    async fn the_switch_off_answers_404(pool: PgPool) {
        let _now = crate::routes::pin_london_now_for_tests(ten_oclock());
        seed_board(&pool).await;
        let router = router(pool, Settings::default());
        let (status, _, _) = get(&router, "/stations/ZBA/board").await;
        assert_eq!(status, StatusCode::NOT_FOUND);
    }

    async fn darwin_marker(pool: &PgPool, fetched_at: &str) {
        sqlx::query(
            "INSERT INTO ingest_freshness (source, fetched_at) VALUES ($1, $2::timestamptz) \
             ON CONFLICT (source) DO UPDATE SET fetched_at = EXCLUDED.fetched_at",
        )
        .bind(common::darwin::FRESHNESS_SOURCE)
        .bind(fetched_at)
        .execute(pool)
        .await
        .unwrap();
    }

    fn live_note() -> Settings {
        Settings {
            live_note: station_board_live::LiveNoteSettings {
                enabled: true,
                ..Default::default()
            },
            ..enabled(&[])
        }
    }

    #[sqlx::test(migrator = "ds_store::migrate::MIGRATOR")]
    #[ignore = "needs DATABASE_URL (a role that can create databases)"]
    async fn the_live_data_note_follows_the_darwin_marker_and_is_inert_when_off(pool: PgPool) {
        let _now = crate::routes::pin_london_now_for_tests(ten_oclock());
        seed_board(&pool).await;
        let uri = "/stations/ZBA/board?limit=30";

        // Off: always true, no marker field, even with no marker at all.
        let (json, _) = board(&router(pool.clone(), enabled(&[])), uri).await;
        assert_eq!(json["liveDataAvailable"], true);
        assert!(json.get("liveDataAsOf").is_none(), "{json}");

        // On, no marker ever: unavailable.
        let router = router(pool.clone(), live_note());
        let (json, _) = board(&router, uri).await;
        assert_eq!(json["liveDataAvailable"], false);
        assert!(json.get("liveDataAsOf").is_none(), "{json}");

        // On, a fresh marker (5 minutes old).
        darwin_marker(&pool, "2099-11-04T09:55:00Z").await;
        let (json, _) = board(&router, uri).await;
        assert_eq!(json["liveDataAvailable"], true);
        assert_eq!(json["liveDataAsOf"], "2099-11-04T09:55:00Z");

        // On, a stale marker (20 minutes old): the rows are unchanged.
        let fresh_uids = uids(&json)
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>();
        darwin_marker(&pool, "2099-11-04T09:40:00Z").await;
        let (json, _) = board(&router, uri).await;
        assert_eq!(json["liveDataAvailable"], false);
        assert_eq!(json["liveDataAsOf"], "2099-11-04T09:40:00Z");
        assert_eq!(uids(&json), fresh_uids);
    }

    #[sqlx::test(migrator = "ds_store::migrate::MIGRATOR")]
    #[ignore = "needs DATABASE_URL (a role that can create databases)"]
    async fn each_platform_outcome_and_status_is_served_and_a_hidden_platform_never_is(
        pool: PgPool,
    ) {
        let _now = crate::routes::pin_london_now_for_tests(ten_oclock());
        seed_board(&pool).await;
        let router = router(pool, enabled(&[]));
        let (status, headers, text) = get(&router, "/stations/ZBA/board?limit=30").await;
        assert_eq!(status, StatusCode::OK, "{text}");
        assert_eq!(
            headers.get(header::CACHE_CONTROL).unwrap(),
            "public, s-maxage=20, stale-while-revalidate=30"
        );
        let board: Value = serde_json::from_str(&text).unwrap();

        // Darwin's hidden platforms are nowhere in the answer.
        for hidden in ["9Z", "9Y"] {
            assert!(!text.contains(hidden), "{hidden} leaked: {text}");
        }

        // The train that has left is gone; the late one is still here.
        assert_eq!(
            uids(&board),
            [
                "ZB0011", "ZB0001", "ZB0002", "ZB0003", "ZB0004", "ZB0005", "ZB0006", "ZB0007",
                "ZB0008", "ZB0009"
            ]
        );
        assert_eq!(board["crs"], "ZBA");
        // No `stations` row: the CORPUS name of the station's TIPLOC.
        assert_eq!(board["name"], "Zed Bay");
        assert_eq!(board["serviceDate"], DATE);
        assert_eq!(
            board["attribution"][0]["licence"],
            "LicenseRef-RDM-Data-Sharing-Agreement"
        );

        let late = row(&board, "ZB0011");
        assert_eq!(late["scheduled"], "09:50");
        assert_eq!(late["expected"], "10:03");
        assert_eq!(late["status"], "delayed");
        assert_eq!(late["delayMinutes"], 13);
        assert_eq!(late["platform"], "2");
        assert_eq!(late["platformStatus"], "expected");

        let confirmed = row(&board, "ZB0001");
        assert_eq!(confirmed["platform"], "4");
        assert_eq!(confirmed["platformStatus"], "confirmed");
        assert_eq!(confirmed["status"], "onTime");
        assert_eq!(confirmed["delayMinutes"], 0);
        assert_eq!(confirmed["destinationCrs"], "ZBB");
        assert_eq!(confirmed["operator"], "ZQ");

        let expected = row(&board, "ZB0002");
        assert_eq!(expected["platform"], "5");
        assert_eq!(expected["platformStatus"], "expected");
        assert_eq!(expected["status"], "delayed");
        assert_eq!(expected["delayMinutes"], 4);
        assert_eq!(expected["expected"], "10:14");

        // Hidden by Darwin: the timetable's platform, labelled a prediction.
        for (uid, booked) in [("ZB0003", "3B"), ("ZB0004", "3C")] {
            let hidden = row(&board, uid);
            assert_eq!(hidden["platform"], booked, "{uid}");
            assert_eq!(hidden["platformStatus"], "likely", "{uid}");
            assert_eq!(hidden["platformBasis"], "booked", "{uid}");
        }
        assert_eq!(row(&board, "ZB0003")["status"], "onTime");

        let booked = row(&board, "ZB0005");
        assert_eq!(booked["platform"], "6");
        assert_eq!(booked["platformStatus"], "booked");
        assert_eq!(booked["platformBasis"], Value::Null);
        assert_eq!(booked["status"], "booked");
        assert_eq!(booked["expected"], Value::Null);
        assert_eq!(booked["delayMinutes"], Value::Null);

        let none = row(&board, "ZB0006");
        assert_eq!(none["platform"], Value::Null);
        assert_eq!(none["platformStatus"], "none");

        let cancelled = row(&board, "ZB0007");
        assert_eq!(cancelled["status"], "cancelled");
        assert_eq!(cancelled["isCancelled"], true);
        assert_eq!(cancelled["platform"], Value::Null);
        assert_eq!(cancelled["platformStatus"], "none");

        // Darwin knows the call but has nothing live: booked, never onTime.
        let silent = row(&board, "ZB0008");
        assert_eq!(silent["status"], "booked");
        assert_eq!(silent["platform"], "7");
        assert_eq!(silent["platformStatus"], "booked");

        let unknown = row(&board, "ZB0009");
        assert_eq!(unknown["status"], "delayed");
        assert_eq!(unknown["delayMinutes"], Value::Null);
        assert_eq!(unknown["expected"], Value::Null);
    }

    #[sqlx::test(migrator = "ds_store::migrate::MIGRATOR")]
    #[ignore = "needs DATABASE_URL (a role that can create databases)"]
    async fn a_location_suppressed_call_never_shows_its_own_platform(pool: PgPool) {
        let _now = crate::routes::pin_london_now_for_tests(ten_oclock());
        station(&pool).await;
        timetable(&pool, DATE, "ZB0030", "10:05:00", 0, None, Some("3D")).await;
        darwin(
            &pool,
            DATE,
            "ZB0030",
            "10:05",
            Darwin {
                platform: Some("9X"),
                location_suppressed: true,
                ..Darwin::default()
            },
        )
        .await;
        let router = router(pool, enabled(&[]));
        let (board, text) = board(&router, "/stations/ZBA/board").await;
        assert!(!text.contains("9X"), "{text}");
        let departure = row(&board, "ZB0030");
        assert_eq!(departure["platform"], "3D");
        assert_eq!(departure["platformStatus"], "likely");
        assert_eq!(departure["platformBasis"], "booked");
    }

    #[sqlx::test(migrator = "ds_store::migrate::MIGRATOR")]
    #[ignore = "needs DATABASE_URL (a role that can create databases)"]
    async fn a_listed_station_shows_its_booked_platform_only_as_a_prediction(pool: PgPool) {
        let _now = crate::routes::pin_london_now_for_tests(ten_oclock());
        seed_board(&pool).await;
        let router = router(pool, enabled(&["ZBA"]));
        let (board, text) = board(&router, "/stations/ZBA/board?limit=30").await;
        for (uid, platform) in [("ZB0005", "6"), ("ZB0008", "7")] {
            let departure = row(&board, uid);
            assert_eq!(departure["platform"], platform, "{uid}");
            assert_eq!(departure["platformStatus"], "likely", "{uid}");
            assert_eq!(departure["platformBasis"], "booked", "{uid}");
        }
        // Nothing derivable: to be announced.
        for uid in ["ZB0006", "ZB0009"] {
            let departure = row(&board, uid);
            assert_eq!(departure["platform"], Value::Null, "{uid}");
            assert_eq!(departure["platformStatus"], "toBeAnnounced", "{uid}");
            assert_eq!(departure["platformBasis"], Value::Null, "{uid}");
        }
        assert!(!text.contains("9Z") && !text.contains("9Y"), "{text}");
        // A public live platform still shows, unlabelled.
        assert_eq!(row(&board, "ZB0001")["platform"], "4");
        assert_eq!(row(&board, "ZB0001")["platformStatus"], "confirmed");
        assert_eq!(row(&board, "ZB0002")["platform"], "5");
    }

    #[sqlx::test(migrator = "ds_store::migrate::MIGRATOR")]
    #[ignore = "needs DATABASE_URL (a role that can create databases)"]
    async fn a_fresh_ldbws_row_with_a_safe_match_beats_the_booked_platform(pool: PgPool) {
        let _now = crate::routes::pin_london_now_for_tests(ten_oclock());
        seed_board(&pool).await;
        let departures = serde_json::json!([{
            "service_id": "token", "operator": "ZQ", "destination_crs": "ZBB",
            "scheduled": "10:25", "estimated": "On time", "is_cancelled": false,
            "delay_minutes": 0, "headcode": "1Z05", "platform": "6L",
        }]);
        sqlx::query("INSERT INTO station_samples (crs, polled_at, departures) VALUES ($1, $2, $3)")
            .bind(CRS)
            .bind(ten_oclock() - chrono::Duration::minutes(1))
            .bind(&departures)
            .execute(&pool)
            .await
            .unwrap();
        let router = router(pool.clone(), enabled(&[]));
        let (fresh, _) = board(&router, "/stations/ZBA/board?limit=30").await;
        let departure = row(&fresh, "ZB0005");
        assert_eq!(departure["platform"], "6L");
        assert_eq!(departure["platformStatus"], "expected");
        // A hidden Darwin platform is not overridden by the board.
        assert_eq!(row(&fresh, "ZB0003")["platformStatus"], "likely");
        assert_eq!(row(&fresh, "ZB0003")["platform"], "3B");

        // An old board says nothing.
        sqlx::query("UPDATE station_samples SET polled_at = $1")
            .bind(ten_oclock() - chrono::Duration::minutes(30))
            .execute(&pool)
            .await
            .unwrap();
        let (stale, _) = board(&router, "/stations/ZBA/board?limit=30").await;
        assert_eq!(row(&stale, "ZB0005")["platform"], "6");
        assert_eq!(row(&stale, "ZB0005")["platformStatus"], "booked");
    }

    /// A train with no live data (Eurostar, a call Darwin does not carry)
    /// stays 15 minutes past its booked time, still `booked`; Darwin's
    /// forecast or actual, when it has one, still decides for the rest.
    #[sqlx::test(migrator = "ds_store::migrate::MIGRATOR")]
    #[ignore = "needs DATABASE_URL (a role that can create databases)"]
    async fn a_booked_only_train_stays_fifteen_minutes_past_its_booked_time(pool: PgPool) {
        let _now = crate::routes::pin_london_now_for_tests(ten_oclock());
        station(&pool).await;
        // Booked 14 minutes ago, 15 ago (the edge), 16 ago, and later.
        timetable(&pool, DATE, "ZB0040", "09:46:00", 0, None, None).await;
        timetable(&pool, DATE, "ZB0041", "09:45:00", 0, None, None).await;
        timetable(&pool, DATE, "ZB0042", "09:44:00", 0, None, None).await;
        timetable(&pool, DATE, "ZB0043", "10:20:00", 0, None, None).await;
        // Booked 12 minutes ago with Darwin on time and not departed: its
        // forecast is the minute it was due, so it is not held.
        timetable(&pool, DATE, "ZB0044", "09:48:00", 0, None, None).await;
        darwin(
            &pool,
            DATE,
            "ZB0044",
            "09:48",
            Darwin {
                forecast: Some("09:48"),
                ..Darwin::default()
            },
        )
        .await;
        let router = router(pool, enabled(&[]));
        let (board, _) = board(&router, "/stations/ZBA/board?limit=30").await;
        assert_eq!(uids(&board), ["ZB0041", "ZB0040", "ZB0043"]);
        for uid in ["ZB0040", "ZB0041"] {
            let held = row(&board, uid);
            assert_eq!(held["status"], "booked", "{uid}");
            assert_eq!(held["expected"], Value::Null, "{uid}");
            assert_eq!(held["delayMinutes"], Value::Null, "{uid}");
        }
        assert_eq!(board["hasMore"], false);
    }

    /// A later (or earlier) Push Port call of a service [`darwin`] gave a
    /// call at [`TIPLOC`]: `public` says whether it is a passenger call.
    async fn other_call(
        pool: &PgPool,
        uid: &str,
        tiploc: &str,
        working: &str,
        public: bool,
        cancelled: bool,
    ) {
        sqlx::query(
            "INSERT INTO darwin_calls (rid, tiploc, wta, wtd, ssd, pta, is_cancelled) \
             VALUES ($1, $2, $3, '', $4, $5, $6)",
        )
        .bind(format!("{DATE}-{uid}"))
        .bind(tiploc)
        .bind(working)
        .bind(date(DATE))
        .bind(public.then(|| working.get(..5).unwrap().to_string()))
        .bind(cancelled)
        .execute(pool)
        .await
        .unwrap();
    }

    /// A part-cancelled service whose every later public call is cancelled
    /// leaves the station for nowhere: its departure is cancelled (and has
    /// no platform), while one with a later call still running, or with
    /// only a passing point cancelled after it, is not.
    #[sqlx::test(migrator = "ds_store::migrate::MIGRATOR")]
    #[ignore = "needs DATABASE_URL (a role that can create databases)"]
    async fn a_departure_with_every_later_call_cancelled_is_cancelled(pool: PgPool) {
        let _now = crate::routes::pin_london_now_for_tests(ten_oclock());
        station(&pool).await;
        let here = || Darwin {
            platform: Some("3"),
            confirmed: true,
            forecast: Some("10:30"),
            ..Darwin::default()
        };
        for (uid, later) in [
            // Everything after this call is cancelled: not running.
            (
                "ZB0080",
                vec![
                    ("ZZZ1", "10:40:00", true, true),
                    ("ZZZ2", "10:50:00", true, true),
                ],
            ),
            // The last call is still running.
            (
                "ZB0081",
                vec![
                    ("ZZZ1", "10:40:00", true, true),
                    ("ZZZ2", "10:50:00", true, false),
                ],
            ),
            // A cancelled passing point is not a call.
            ("ZB0082", vec![("ZZZ1", "10:40:00", false, true)]),
            // The train really ends here (nothing later): booked data only.
            ("ZB0083", vec![]),
            // A call before this one (cancelled) is not a later call.
            (
                "ZB0084",
                vec![
                    ("ZZZ1", "10:10:00", true, true),
                    ("ZZZ2", "10:50:00", true, false),
                ],
            ),
        ] {
            timetable(&pool, DATE, uid, "10:30:00", 0, None, None).await;
            darwin(&pool, DATE, uid, "10:30:00", here()).await;
            for (tiploc, working, public, cancelled) in later {
                other_call(&pool, uid, tiploc, working, public, cancelled).await;
            }
        }
        let router = router(pool, enabled(&[]));
        let (board, _) = board(&router, "/stations/ZBA/board?limit=30").await;
        let cancelled = row(&board, "ZB0080");
        assert_eq!(cancelled["status"], "cancelled");
        assert_eq!(cancelled["isCancelled"], true);
        assert_eq!(cancelled["platformStatus"], "none");
        for uid in ["ZB0081", "ZB0082", "ZB0083", "ZB0084"] {
            assert_eq!(row(&board, uid)["isCancelled"], false, "{uid}");
        }
    }

    /// The later calls are found across midnight, and a call hours before
    /// this one is not "later".
    #[sqlx::test(migrator = "ds_store::migrate::MIGRATOR")]
    #[ignore = "needs DATABASE_URL (a role that can create databases)"]
    async fn the_end_of_a_part_cancelled_service_is_found_across_midnight(pool: PgPool) {
        for (uid, here, later) in [
            (
                "ZB0090",
                "23:50:00",
                vec![("ZZZ1", "00:10:00", true), ("ZZZ2", "00:30:00", true)],
            ),
            ("ZB0091", "23:50:00", vec![("ZZZ1", "23:40:00", true)]),
        ] {
            darwin(&pool, DATE, uid, here, Darwin::default()).await;
            for (tiploc, working, cancelled) in later {
                other_call(&pool, uid, tiploc, working, true, cancelled).await;
            }
        }
        let calls = station_board::darwin_calls_at(
            &pool,
            &[
                ("ZB0090".to_string(), date(DATE)),
                ("ZB0091".to_string(), date(DATE)),
            ],
            &[TIPLOC.to_string()],
        )
        .await
        .unwrap();
        let ends = |uid: &str| calls[&(uid.to_string(), date(DATE))][0].terminates_here;
        assert!(ends("ZB0090"));
        assert!(!ends("ZB0091"));
    }

    #[sqlx::test(migrator = "ds_store::migrate::MIGRATOR")]
    #[ignore = "needs DATABASE_URL (a role that can create databases)"]
    async fn limit_cuts_the_board_and_bad_input_is_a_400_or_404(pool: PgPool) {
        let _now = crate::routes::pin_london_now_for_tests(ten_oclock());
        seed_board(&pool).await;
        let router = router(pool, enabled(&[]));
        let (two, _) = board(&router, "/stations/ZBA/board?limit=2").await;
        assert_eq!(uids(&two), ["ZB0011", "ZB0001"]);
        let (default, _) = board(&router, "/stations/ZBA/board").await;
        assert_eq!(default["departures"].as_array().unwrap().len(), 8);
        // Ten rows are on the board: `hasMore` says whether `limit` cut any.
        assert_eq!(two["hasMore"], true);
        assert_eq!(default["hasMore"], true);
        let (nine, _) = board(&router, "/stations/ZBA/board?limit=9").await;
        assert_eq!(nine["hasMore"], true);
        let (ten, _) = board(&router, "/stations/ZBA/board?limit=10").await;
        assert_eq!(ten["departures"].as_array().unwrap().len(), 10);
        assert_eq!(ten["hasMore"], false);
        let (all, _) = board(&router, "/stations/ZBA/board?limit=30").await;
        assert_eq!(all["hasMore"], false);
        for uri in [
            "/stations/ZBA/board?limit=0",
            "/stations/ZB/board",
            "/stations/ZBA/board?date=tomorrow",
            "/stations/ZBA/board?operator=ZZZ",
        ] {
            assert_eq!(get(&router, uri).await.0, StatusCode::BAD_REQUEST, "{uri}");
        }
        // Not on the timetable at all.
        assert_eq!(
            get(&router, "/stations/ZBC/board").await.0,
            StatusCode::NOT_FOUND
        );
    }

    /// `operatorName` comes from `tocs`, else `operator-names.csv` (`LF`,
    /// `TW`, `QC`), else is `null` with the code still given.
    #[sqlx::test(migrator = "ds_store::migrate::MIGRATOR")]
    #[ignore = "needs DATABASE_URL (a role that can create databases)"]
    async fn operator_names_fall_back_to_the_display_name_file(pool: PgPool) {
        let _now = crate::routes::pin_london_now_for_tests(ten_oclock());
        station(&pool).await;
        sqlx::query(
            "INSERT INTO tocs (atoc_code, name, legal_name) VALUES ('ZQ', 'Zed Quick', 'Zed Quick')",
        )
        .execute(&pool)
        .await
        .unwrap();
        for (i, atoc) in ["LF", "TW", "QC", "ZQ", "ZX"].into_iter().enumerate() {
            let uid = format!("ZB07{i}0");
            timetable(
                &pool,
                DATE,
                &uid,
                &format!("11:{:02}:00", i * 5),
                0,
                None,
                None,
            )
            .await;
            sqlx::query(
                "UPDATE schedule_destination_departures SET operator_atoc = $1 WHERE train_uid = $2",
            )
            .bind(atoc)
            .bind(&uid)
            .execute(&pool)
            .await
            .unwrap();
        }
        let router = router(pool, enabled(&[]));
        let (body, _) = board(&router, "/stations/ZBA/board?limit=30").await;
        for (uid, code, name) in [
            ("ZB0700", "LF", Some("Lumo")),
            ("ZB0710", "TW", Some("Tyne and Wear Metro")),
            ("ZB0720", "QC", Some("CalMac")),
            ("ZB0730", "ZQ", Some("Zed Quick")),
            ("ZB0740", "ZX", None),
        ] {
            let row = row(&body, uid);
            assert_eq!(row["operator"], code);
            assert_eq!(row["operatorName"], serde_json::json!(name), "{code}");
        }
    }

    /// A known station with no trains on the date (closed for engineering
    /// works) has an empty `200` board, either kind; a code nobody knows is
    /// a `404`, however the date reads.
    #[sqlx::test(migrator = "ds_store::migrate::MIGRATOR")]
    #[ignore = "needs DATABASE_URL (a role that can create databases)"]
    async fn a_known_station_with_nothing_scheduled_has_an_empty_board(pool: PgPool) {
        let _now = crate::routes::pin_london_now_for_tests(ten_oclock());
        station(&pool).await;
        // Trains on another date only.
        timetable(&pool, "2099-11-05", "ZB0099", "11:00:00", 0, None, None).await;
        // A station known by `stations` alone.
        sqlx::query("INSERT INTO stations (crs, name) VALUES ('ZBK', 'Zed Known')")
            .execute(&pool)
            .await
            .unwrap();
        let router = router(pool, enabled(&[]));
        for uri in [
            "/stations/ZBA/board",
            "/stations/ZBA/board?board=arrivals",
            "/stations/ZBK/board",
            "/stations/ZBK/board?board=arrivals",
            "/stations/zba/board?date=2099-11-03",
        ] {
            let (status, _, body) = get(&router, uri).await;
            assert_eq!(status, StatusCode::OK, "{uri}: {body}");
            let board: Value = serde_json::from_str(&body).unwrap();
            assert_eq!(board["departures"], serde_json::json!([]), "{uri}");
            if uri.contains("arrivals") {
                assert_eq!(board["board"], "arrivals", "{uri}");
                assert_eq!(board["arrivals"], serde_json::json!([]), "{uri}");
            } else {
                assert_eq!(board["board"], "departures", "{uri}");
            }
            assert!(
                board["attribution"]
                    .as_array()
                    .is_some_and(|a| !a.is_empty())
            );
        }
        let (zbk, _) = board(&router, "/stations/ZBK/board").await;
        assert_eq!(zbk["name"], "Zed Known");
        // The day with trains still has them.
        let (other, _) = board(&router, "/stations/ZBA/board?date=2099-11-05").await;
        assert_eq!(uids(&other), ["ZB0099"]);
        for uri in [
            "/stations/ZQQ/board",
            "/stations/ZQQ/board?board=arrivals",
            "/stations/RDZ/board",
        ] {
            assert_eq!(get(&router, uri).await.0, StatusCode::NOT_FOUND, "{uri}");
        }
    }

    #[sqlx::test(migrator = "ds_store::migrate::MIGRATOR")]
    #[ignore = "needs DATABASE_URL (a role that can create databases)"]
    async fn the_known_station_probe_uses_its_indexes(pool: PgPool) {
        let literal =
            |crs: &str| station_board::KNOWN_STATION_SQL.replace("$1", &format!("'{crs}'"));
        let mut tx = pool.begin().await.unwrap();
        sqlx::query("SET LOCAL enable_seqscan = off")
            .execute(&mut *tx)
            .await
            .unwrap();
        let lines: Vec<String> = sqlx::query_scalar(&format!("EXPLAIN {}", literal("ZBA")))
            .fetch_all(&mut *tx)
            .await
            .unwrap();
        let plan = lines.join("\n");
        assert!(plan.contains("stations_pkey"), "{plan}");
        assert!(plan.contains("tiploc_crs_crs_idx"), "{plan}");
        assert!(!plan.contains("Seq Scan"), "{plan}");
    }

    #[sqlx::test(migrator = "ds_store::migrate::MIGRATOR")]
    #[ignore = "needs DATABASE_URL (a role that can create databases)"]
    async fn just_after_midnight_the_board_has_the_previous_days_late_trains(pool: PgPool) {
        // 00:20 London on 2099-11-05.
        let _now = crate::routes::pin_london_now_for_tests(
            Utc.with_ymd_and_hms(2099, 11, 5, 0, 20, 0).unwrap(),
        );
        station(&pool).await;
        // Service date 11-04's train, 00:30 on day 1, running 4 late.
        timetable(
            &pool,
            "2099-11-04",
            "ZB0020",
            "00:30:00",
            1,
            None,
            Some("3"),
        )
        .await;
        darwin(
            &pool,
            "2099-11-04",
            "ZB0020",
            "00:30",
            Darwin {
                platform: Some("3"),
                confirmed: true,
                forecast: Some("00:34"),
                ..Darwin::default()
            },
        )
        .await;
        timetable(
            &pool,
            "2099-11-05",
            "ZB0021",
            "00:40:00",
            0,
            None,
            Some("5"),
        )
        .await;
        let router = router(pool, enabled(&[]));
        let (board, _) = board(&router, "/stations/ZBA/board").await;
        assert_eq!(board["serviceDate"], "2099-11-05");
        assert_eq!(uids(&board), ["ZB0020", "ZB0021"]);
        let late = row(&board, "ZB0020");
        assert_eq!(late["serviceDate"], "2099-11-04");
        assert_eq!(late["scheduled"], "00:30");
        assert_eq!(late["dayOffset"], 1);
        assert_eq!(late["expected"], "00:34");
        assert_eq!(late["expectedDayOffset"], 1);
        assert_eq!(late["status"], "delayed");
        assert_eq!(late["platform"], "3");
        assert_eq!(late["platformStatus"], "confirmed");
        let next = row(&board, "ZB0021");
        assert_eq!(next["serviceDate"], "2099-11-05");
        assert_eq!(next["dayOffset"], 0);
        assert_eq!(next["platformStatus"], "booked");
    }

    /// One timetable arrival at [`CRS`], for a train that calls (or ends)
    /// there, from `ZQO` to `destination`.
    struct Arriving<'a> {
        uid: &'a str,
        /// The train's true origin; the station itself for a train that
        /// starts here.
        origin: &'a str,
        destination: &'a str,
        /// Working arrival at the station (`HH:MM:SS`); `None` for a train
        /// starting here.
        arrival: Option<&'a str>,
        public_arrival: Option<&'a str>,
        /// Working departure from the station (a through train's row).
        departure: &'a str,
        can_alight: bool,
        day_offset: i16,
        booked_platform: Option<&'a str>,
    }

    impl<'a> Arriving<'a> {
        fn calls(uid: &'a str, arrival: &'a str, departure: &'a str) -> Self {
            Self {
                uid,
                origin: "ZQO",
                destination: "ZQT",
                arrival: Some(arrival),
                public_arrival: Some(arrival),
                departure,
                can_alight: true,
                day_offset: 0,
                booked_platform: None,
            }
        }

        /// Ends here, arriving at `arrival`.
        fn ends(uid: &'a str, arrival: &'a str) -> Self {
            Self {
                destination: CRS,
                ..Self::calls(uid, arrival, "00:00:00")
            }
        }
    }

    /// The timetable for an arriving train. A through train has its call
    /// row at [`CRS`]; a terminating one has an earlier call at `ZBX` (the
    /// terminus has no row of its own), both with the destination arrival.
    async fn arriving(pool: &PgPool, service_date: &str, train: &Arriving<'_>) {
        let dest_arrival = if train.destination == CRS {
            train.arrival
        } else {
            Some("23:00:00")
        };
        let (call_crs, call_arrival, call_public) = if train.destination == CRS {
            ("ZBX", None, None)
        } else {
            (CRS, train.arrival, train.public_arrival)
        };
        // A train starting here: its origin row, no arrival.
        let origin_row = train.origin == CRS;
        sqlx::query(
            "INSERT INTO schedule_destination_departures \
                (service_date, destination_crs, scheduled, train_uid, origin_crs, \
                 true_origin_crs, day_offset, public_departure, operator_atoc, headcode, \
                 calling_point_arrival, public_calling_point_arrival, destination_arrival, \
                 public_destination_arrival, destination_arrival_day_offset, can_alight) \
             VALUES ($1, $2, $3, $4, $5, $6, $7, $3, 'ZQ', '1A23', $8, $9, $10, $11, $12, $13)",
        )
        .bind(date(service_date))
        .bind(train.destination)
        .bind(time(train.departure))
        .bind(train.uid)
        .bind(call_crs)
        .bind(train.origin)
        .bind(train.day_offset)
        .bind(call_arrival.filter(|_| !origin_row).map(time))
        .bind(call_public.filter(|_| !origin_row).map(time))
        .bind(dest_arrival.map(time))
        .bind(
            train
                .public_arrival
                .filter(|_| train.destination == CRS)
                .map(time),
        )
        .bind(train.day_offset)
        .bind(train.can_alight)
        .execute(pool)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO schedule_calling_points_full \
                (service_date, uid, seq, tiploc, kind, booked_arrival, booked_departure, \
                 day_offset, platform) \
             VALUES ($1, $2, 1, $3, $4, $5, $6, $7, $8)",
        )
        .bind(date(service_date))
        .bind(train.uid)
        .bind(TIPLOC)
        .bind(if train.destination == CRS {
            "terminate"
        } else {
            "intermediate"
        })
        .bind(train.arrival.map(time))
        .bind(
            (train.destination != CRS)
                .then_some(train.departure)
                .map(time),
        )
        .bind(train.day_offset)
        .bind(train.booked_platform)
        .execute(pool)
        .await
        .unwrap();
    }

    /// The arrivals scenario, all at [`CRS`] on [`DATE`] with the clock at
    /// 10:00.
    #[expect(
        clippy::too_many_lines,
        reason = "test code: one fixture per outcome, read top to bottom"
    )]
    async fn seed_arrivals(pool: &PgPool) {
        station(pool).await;
        // Arrived at 09:51: gone.
        arriving(
            pool,
            DATE,
            &Arriving::calls("ZA0003", "09:50:00", "09:52:00"),
        )
        .await;
        darwin(
            pool,
            DATE,
            "ZA0003",
            "09:52",
            Darwin {
                wta: "09:50",
                platform: Some("1"),
                arrival_actual: Some("09:51"),
                ..Darwin::default()
            },
        )
        .await;
        // Booked 09:52, forecast 10:03: still due, 11 late.
        arriving(
            pool,
            DATE,
            &Arriving::calls("ZA0004", "09:52:00", "09:54:00"),
        )
        .await;
        darwin(
            pool,
            DATE,
            "ZA0004",
            "09:54",
            Darwin {
                wta: "09:52",
                platform: Some("2"),
                arrival_forecast: Some("10:03"),
                // Its DEPARTURE data is something else entirely.
                forecast: Some("10:20"),
                ..Darwin::default()
            },
        )
        .await;
        // Confirmed, on time.
        arriving(
            pool,
            DATE,
            &Arriving::calls("ZA0001", "10:05:00", "10:06:00"),
        )
        .await;
        darwin(
            pool,
            DATE,
            "ZA0001",
            "10:06",
            Darwin {
                wta: "10:05",
                platform: Some("4"),
                confirmed: true,
                arrival_forecast: Some("10:05"),
                ..Darwin::default()
            },
        )
        .await;
        // Expected platform, 4 late.
        arriving(
            pool,
            DATE,
            &Arriving::calls("ZA0002", "10:10:00", "10:11:00"),
        )
        .await;
        darwin(
            pool,
            DATE,
            "ZA0002",
            "10:11",
            Darwin {
                wta: "10:10",
                platform: Some("5"),
                arrival_forecast: Some("10:14"),
                ..Darwin::default()
            },
        )
        .await;
        // Pick-up only: nobody gets off.
        arriving(
            pool,
            DATE,
            &Arriving {
                can_alight: false,
                ..Arriving::calls("ZA0009", "10:15:00", "10:16:00")
            },
        )
        .await;
        // No Darwin: the booked platform; the board's LDBWS row (below) is
        // not used for arrivals.
        arriving(
            pool,
            DATE,
            &Arriving {
                booked_platform: Some("6"),
                ..Arriving::calls("ZA0005", "10:20:00", "10:21:00")
            },
        )
        .await;
        // Starts here: a departure, never an arrival.
        arriving(
            pool,
            DATE,
            &Arriving {
                origin: CRS,
                arrival: None,
                public_arrival: None,
                ..Arriving::calls("ZA0006", "10:25:00", "10:26:00")
            },
        )
        .await;
        // Ends here, Darwin hides the platform; the timetable says 3B.
        arriving(
            pool,
            DATE,
            &Arriving {
                booked_platform: Some("3B"),
                ..Arriving::ends("ZA0007", "10:30:00")
            },
        )
        .await;
        darwin(
            pool,
            DATE,
            "ZA0007",
            "",
            Darwin {
                wta: "10:30",
                platform: Some("9Z"),
                platform_suppressed: true,
                arrival_forecast: Some("10:30"),
                ..Darwin::default()
            },
        )
        .await;
        // Ends here, no Darwin: the booked platform 7.
        arriving(
            pool,
            DATE,
            &Arriving {
                booked_platform: Some("7"),
                ..Arriving::ends("ZA0008", "10:40:00")
            },
        )
        .await;
        // Ends here, cancelled.
        arriving(pool, DATE, &Arriving::ends("ZA0010", "10:50:00")).await;
        darwin(
            pool,
            DATE,
            "ZA0010",
            "",
            Darwin {
                wta: "10:50",
                platform: Some("8"),
                cancelled: true,
                cancel_reason: Some("100"),
                ..Darwin::default()
            },
        )
        .await;
        // Arrived more than 15 minutes ago with no live data: off the board.
        arriving(pool, DATE, &Arriving::ends("ZA0011", "09:30:00")).await;
        // A station's departures board row sharing a key with ZA0005: the
        // arrivals board must not take its platform.
        let board = serde_json::json!([{
            "service_id": "token", "operator": "ZQ", "destination_crs": "ZQT",
            "scheduled": "10:20", "estimated": "On time", "is_cancelled": false,
            "delay_minutes": 0, "headcode": "1A23", "platform": "6L",
        }]);
        sqlx::query("INSERT INTO station_samples (crs, polled_at, departures) VALUES ($1, $2, $3)")
            .bind(CRS)
            .bind(ten_oclock() - chrono::Duration::minutes(1))
            .bind(&board)
            .execute(pool)
            .await
            .unwrap();
    }

    fn arrivals(board: &Value) -> Vec<&str> {
        board["arrivals"]
            .as_array()
            .unwrap()
            .iter()
            .map(|d| d["uid"].as_str().unwrap())
            .collect()
    }

    fn arrival<'a>(board: &'a Value, uid: &str) -> &'a Value {
        board["arrivals"]
            .as_array()
            .unwrap()
            .iter()
            .find(|d| d["uid"] == uid)
            .unwrap_or_else(|| panic!("{uid} is not on the board: {board}"))
    }

    #[sqlx::test(migrator = "ds_store::migrate::MIGRATOR")]
    #[ignore = "needs DATABASE_URL (a role that can create databases)"]
    async fn the_arrivals_board_serves_arrivals_and_terminating_trains_only(pool: PgPool) {
        let _now = crate::routes::pin_london_now_for_tests(ten_oclock());
        seed_arrivals(&pool).await;
        let router = router(pool, enabled(&[]));
        let (status, headers, text) =
            get(&router, "/stations/ZBA/board?board=arrivals&limit=30").await;
        assert_eq!(status, StatusCode::OK, "{text}");
        assert_eq!(
            headers.get(header::CACHE_CONTROL).unwrap(),
            "public, s-maxage=20, stale-while-revalidate=30"
        );
        let board: Value = serde_json::from_str(&text).unwrap();
        assert_eq!(board["board"], "arrivals");
        assert_eq!(board["departures"], serde_json::json!([]));
        assert_eq!(board["serviceDate"], DATE);
        assert!(!text.contains("9Z") && !text.contains("6L"), "{text}");

        // Gone (arrived), pick-up only, starting here and long past are
        // not on it; the late one and the terminating ones are.
        assert_eq!(
            arrivals(&board),
            [
                "ZA0004", "ZA0001", "ZA0002", "ZA0005", "ZA0007", "ZA0008", "ZA0010"
            ]
        );

        let late = arrival(&board, "ZA0004");
        assert_eq!(late["scheduled"], "09:52");
        assert_eq!(late["expected"], "10:03");
        assert_eq!(late["status"], "delayed");
        assert_eq!(late["delayMinutes"], 11);
        assert_eq!(late["platform"], "2");
        assert_eq!(late["platformStatus"], "expected");
        assert_eq!(late["originCrs"], "ZQO");
        assert_eq!(late["destinationCrs"], "ZQT");
        assert_eq!(late["terminates"], false);
        assert_eq!(late["operator"], "ZQ");
        assert_eq!(late["headcode"], "1A23");

        let confirmed = arrival(&board, "ZA0001");
        assert_eq!(confirmed["scheduled"], "10:05");
        assert_eq!(confirmed["status"], "onTime");
        assert_eq!(confirmed["delayMinutes"], 0);
        assert_eq!(confirmed["platform"], "4");
        assert_eq!(confirmed["platformStatus"], "confirmed");

        let expected = arrival(&board, "ZA0002");
        assert_eq!(expected["expected"], "10:14");
        assert_eq!(expected["delayMinutes"], 4);
        assert_eq!(expected["platformStatus"], "expected");

        // No Darwin: booked; the departures board's LDBWS 6L is not used.
        let booked = arrival(&board, "ZA0005");
        assert_eq!(booked["status"], "booked");
        assert_eq!(booked["expected"], Value::Null);
        assert_eq!(booked["platform"], "6");
        assert_eq!(booked["platformStatus"], "booked");

        // Terminating, Darwin hides the platform.
        let hidden = arrival(&board, "ZA0007");
        assert_eq!(hidden["terminates"], true);
        assert_eq!(hidden["originCrs"], "ZQO");
        assert_eq!(hidden["destinationCrs"], CRS);
        assert_eq!(hidden["scheduled"], "10:30");
        assert_eq!(hidden["platform"], "3B");
        assert_eq!(hidden["platformStatus"], "likely");
        assert_eq!(hidden["platformBasis"], "booked");
        assert_eq!(hidden["status"], "onTime");

        let ends = arrival(&board, "ZA0008");
        assert_eq!(ends["terminates"], true);
        assert_eq!(ends["platform"], "7");
        assert_eq!(ends["platformStatus"], "booked");

        let cancelled = arrival(&board, "ZA0010");
        assert_eq!(cancelled["status"], "cancelled");
        assert_eq!(cancelled["isCancelled"], true);
        assert_eq!(cancelled["platformStatus"], "none");
        assert_eq!(cancelled["platform"], Value::Null);
    }

    #[sqlx::test(migrator = "ds_store::migrate::MIGRATOR")]
    #[ignore = "needs DATABASE_URL (a role that can create databases)"]
    async fn a_listed_station_shows_its_booked_platform_only_as_a_prediction_on_the_arrivals_board(
        pool: PgPool,
    ) {
        let _now = crate::routes::pin_london_now_for_tests(ten_oclock());
        seed_arrivals(&pool).await;
        let router = router(pool, enabled(&["ZBA"]));
        let (board, text) = board(&router, "/stations/ZBA/board?board=arrivals&limit=30").await;
        for uid in ["ZA0005", "ZA0007", "ZA0008"] {
            let row = arrival(&board, uid);
            assert_eq!(row["platformStatus"], "likely", "{uid}");
            assert_eq!(row["platformBasis"], "booked", "{uid}");
            assert!(row["platform"].is_string(), "{uid}");
        }
        assert!(!text.contains("9Z"), "{text}");
        // A public live platform still shows.
        assert_eq!(arrival(&board, "ZA0001")["platform"], "4");
    }

    #[sqlx::test(migrator = "ds_store::migrate::MIGRATOR")]
    #[ignore = "needs DATABASE_URL (a role that can create databases)"]
    async fn the_arrivals_board_limits_filters_and_the_departures_board_is_unchanged(pool: PgPool) {
        let _now = crate::routes::pin_london_now_for_tests(ten_oclock());
        seed_arrivals(&pool).await;
        seed_board(&pool).await;
        let router = router(pool, enabled(&[]));
        let (two, _) = board(&router, "/stations/ZBA/board?board=ARRIVALS&limit=2").await;
        assert_eq!(arrivals(&two), ["ZA0004", "ZA0001"]);
        let (all, _) = board(&router, "/stations/ZBA/board?board=arrivals&limit=30").await;
        let (zq, _) = board(
            &router,
            "/stations/ZBA/board?board=arrivals&operator=zq&limit=30",
        )
        .await;
        assert_eq!(all["arrivals"], zq["arrivals"]);
        // An operator no train of the day has is a 400, as for departures.
        assert_eq!(
            get(&router, "/stations/ZBA/board?board=arrivals&operator=ZZZ")
                .await
                .0,
            StatusCode::BAD_REQUEST
        );

        // The departures board: the default and the explicit value agree,
        // carry no arrivals and no arrival-only trains.
        let (default, text) = board(&router, "/stations/ZBA/board?limit=30").await;
        let (explicit, _) = board(&router, "/stations/ZBA/board?board=departures&limit=30").await;
        assert_eq!(default["departures"], explicit["departures"]);
        assert_eq!(default["board"], "departures");
        assert!(default.get("arrivals").is_none(), "{text}");
        assert_eq!(row(&default, "ZB0001")["platform"], "4");
        // And its rows are the departure fields: no origin.
        assert!(row(&default, "ZB0001").get("originCrs").is_none());

        assert_eq!(
            get(&router, "/stations/ZBA/board?board=bogus").await.0,
            StatusCode::BAD_REQUEST
        );
        // A station with no timetable at all.
        assert_eq!(
            get(&router, "/stations/ZBC/board?board=arrivals").await.0,
            StatusCode::NOT_FOUND
        );
    }

    #[sqlx::test(migrator = "ds_store::migrate::MIGRATOR")]
    #[ignore = "needs DATABASE_URL (a role that can create databases)"]
    async fn a_station_that_only_ends_trains_has_an_arrivals_board(pool: PgPool) {
        let _now = crate::routes::pin_london_now_for_tests(ten_oclock());
        // ZBT is nobody's calling point or origin: trains only end there.
        sqlx::query(
            "INSERT INTO schedule_destination_departures \
                (service_date, destination_crs, scheduled, train_uid, origin_crs, \
                 true_origin_crs, public_departure, operator_atoc, destination_arrival, \
                 public_destination_arrival) \
             VALUES ($1, 'ZBT', '09:30:00', 'ZT0001', 'ZBX', 'ZQO', '09:30:00', 'ZQ', \
                     '10:20:00', '10:20:00')",
        )
        .bind(date(DATE))
        .execute(&pool)
        .await
        .unwrap();
        let router = router(pool, enabled(&[]));
        let (board, _) = board(&router, "/stations/ZBT/board?board=arrivals").await;
        assert_eq!(arrivals(&board), ["ZT0001"]);
        assert_eq!(arrival(&board, "ZT0001")["terminates"], true);
        // The departures board of the same station has nothing, and nobody
        // knows ZBT as a station (no `stations` or `tiploc_crs` row): a 404.
        assert_eq!(
            get(&router, "/stations/ZBT/board").await.0,
            StatusCode::NOT_FOUND
        );
    }

    fn london(raw: &str) -> chrono::DateTime<Utc> {
        raw.parse().unwrap()
    }

    fn expected(at: &str) -> Darwin<'_> {
        Darwin {
            forecast: Some(at),
            ..Darwin::default()
        }
    }

    /// A train stays on the departures board until Darwin says it left,
    /// however long ago it was booked, and one that is over does not.
    #[sqlx::test(migrator = "ds_store::migrate::MIGRATOR")]
    #[ignore = "needs DATABASE_URL (a role that can create databases)"]
    async fn a_late_train_stays_until_it_leaves(pool: PgPool) {
        let _now = crate::routes::pin_london_now_for_tests(london("2099-11-04T10:16:00Z"));
        station(&pool).await;
        let delayed = || Darwin {
            delayed: true,
            ..Darwin::default()
        };
        for (uid, booked, call) in [
            // On the board: 40 minutes late, nearly five hours late, and
            // late by an unknown time (one with a forecast since passed).
            ("ZL0001", "10:00", expected("10:40")),
            ("ZL0002", "06:00", expected("10:50")),
            ("ZL0003", "09:00", delayed()),
            (
                "ZL0004",
                "09:10",
                Darwin {
                    delayed: true,
                    ..expected("09:30")
                },
            ),
            // Not: left late, never reported, late by an unknown time for
            // over two hours, cancelled and past its last forecast.
            (
                "ZL0005",
                "09:00",
                Darwin {
                    actual: Some("10:05"),
                    ..expected("10:05")
                },
            ),
            ("ZL0006", "07:00", expected("07:05")),
            ("ZL0007", "08:00", delayed()),
            (
                "ZL0008",
                "09:20",
                Darwin {
                    cancelled: true,
                    ..expected("10:05")
                },
            ),
            // Not: it now ends here, Darwin has closed it.
            ("ZL0009", "09:25", expected("10:05")),
            ("ZL0010", "09:30", delayed()),
        ] {
            timetable(&pool, DATE, uid, &format!("{booked}:00"), 0, None, None).await;
            darwin(&pool, DATE, uid, booked, call).await;
        }
        other_call(&pool, "ZL0009", "ZZZ1", "09:40:00", true, true).await;
        sqlx::query("UPDATE darwin_services SET deactivated = true WHERE uid = 'ZL0010'")
            .execute(&pool)
            .await
            .unwrap();
        // The timetable's word alone is held 15 minutes, as before.
        timetable(&pool, DATE, "ZL0011", "10:00:00", 0, None, None).await;
        timetable(&pool, DATE, "ZL0012", "10:01:00", 0, None, None).await;
        timetable(&pool, DATE, "ZL0013", "10:30:00", 0, None, None).await;
        sqlx::query(
            "UPDATE schedule_destination_departures SET operator_atoc = 'ZX' \
             WHERE train_uid = 'ZL0002'",
        )
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query("INSERT INTO tocs (atoc_code, name, legal_name) VALUES ('ZQ', 'Zed', 'Zed')")
            .execute(&pool)
            .await
            .unwrap();

        let router = router(pool, enabled(&[]));
        let (all, _) = board(&router, "/stations/ZBA/board?limit=30").await;
        assert_eq!(
            uids(&all),
            ["ZL0002", "ZL0003", "ZL0004", "ZL0001", "ZL0012", "ZL0013"]
        );
        assert_eq!(all["hasMore"], false);
        let late = row(&all, "ZL0001");
        assert_eq!(late["status"], "delayed");
        assert_eq!(late["scheduled"], "10:00");
        assert_eq!(late["expected"], "10:40");
        assert_eq!(late["delayMinutes"], 40);
        assert_eq!(row(&all, "ZL0002")["delayMinutes"], 290);
        for uid in ["ZL0003", "ZL0004"] {
            let unknown = row(&all, uid);
            assert_eq!(unknown["status"], "delayed", "{uid}");
            assert_eq!(unknown["expected"], Value::Null, "{uid}");
            assert_eq!(unknown["delayMinutes"], Value::Null, "{uid}");
        }
        // The late trains count for `limit` and `hasMore`, for half of it.
        let (two, _) = board(&router, "/stations/ZBA/board?limit=2").await;
        assert_eq!(uids(&two), ["ZL0001", "ZL0013"]);
        assert_eq!(two["hasMore"], true);
        // After the ones with a time comes "delayed, time unknown", also when
        // it has a forecast since passed; then the one with no live data.
        let (four, _) = board(&router, "/stations/ZBA/board?limit=4").await;
        assert_eq!(uids(&four), ["ZL0002", "ZL0004", "ZL0001", "ZL0013"]);
        let (six, _) = board(&router, "/stations/ZBA/board?limit=6").await;
        assert_eq!(six["hasMore"], false);
        let (filtered, _) = board(&router, "/stations/ZBA/board?limit=30&operator=ZQ").await;
        assert_eq!(
            uids(&filtered),
            ["ZL0003", "ZL0004", "ZL0001", "ZL0012", "ZL0013"]
        );
    }

    /// Late trains take at most half of the rows asked for while there are
    /// upcoming ones for the rest. The ones expected soonest are kept, and
    /// the board stays in booked order.
    #[sqlx::test(migrator = "ds_store::migrate::MIGRATOR")]
    #[ignore = "needs DATABASE_URL (a role that can create databases)"]
    async fn late_trains_leave_room_for_upcoming_ones(pool: PgPool) {
        let _now = crate::routes::pin_london_now_for_tests(london("2099-11-04T10:16:00Z"));
        station(&pool).await;
        for (uid, booked, forecast) in [
            ("ZL0110", "09:00", "10:20"),
            ("ZL0111", "09:10", "10:50"),
            ("ZL0112", "09:20", "10:30"),
            ("ZL0113", "09:30", "10:40"),
            ("ZL0114", "09:40", "10:25"),
        ] {
            timetable(&pool, DATE, uid, &format!("{booked}:00"), 0, None, None).await;
            darwin(&pool, DATE, uid, booked, expected(forecast)).await;
        }
        // Booked 5 minutes ago with no word since.
        timetable(&pool, DATE, "ZL0115", "10:11:00", 0, None, None).await;
        // Upcoming, the first at this very minute and running late.
        for (uid, booked) in [
            ("ZL0120", "10:16"),
            ("ZL0121", "10:20"),
            ("ZL0122", "10:21"),
            ("ZL0123", "10:22"),
            ("ZL0124", "10:23"),
        ] {
            timetable(&pool, DATE, uid, &format!("{booked}:00"), 0, None, None).await;
        }
        darwin(&pool, DATE, "ZL0120", "10:16", expected("10:35")).await;
        sqlx::query(
            "UPDATE schedule_destination_departures SET operator_atoc = 'ZX' \
             WHERE train_uid IN ('ZL0121', 'ZL0122', 'ZL0123', 'ZL0124')",
        )
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO tocs (atoc_code, name, legal_name) \
             VALUES ('ZQ', 'Zed', 'Zed'), ('ZX', 'Zex', 'Zex')",
        )
        .execute(&pool)
        .await
        .unwrap();
        let router = router(pool, enabled(&[]));
        for (query, shown, more) in [
            // The default 8 rows: 4 and 4.
            (
                "",
                &[
                    "ZL0110", "ZL0112", "ZL0113", "ZL0114", "ZL0120", "ZL0121", "ZL0122", "ZL0123",
                ][..],
                true,
            ),
            // An odd limit gives the late ones the extra row.
            (
                "limit=5",
                &["ZL0110", "ZL0112", "ZL0114", "ZL0120", "ZL0121"],
                true,
            ),
            ("limit=1", &["ZL0110"], true),
            // Too few upcoming trains: late ones fill the space.
            (
                "limit=4&operator=ZQ",
                &["ZL0110", "ZL0112", "ZL0114", "ZL0120"],
                true,
            ),
            (
                "limit=10",
                &[
                    "ZL0110", "ZL0111", "ZL0112", "ZL0113", "ZL0114", "ZL0120", "ZL0121", "ZL0122",
                    "ZL0123", "ZL0124",
                ],
                true,
            ),
            // No late ones: upcoming trains fill it.
            ("limit=3&operator=ZX", &["ZL0121", "ZL0122", "ZL0123"], true),
            // Room for all.
            (
                "limit=11",
                &[
                    "ZL0110", "ZL0111", "ZL0112", "ZL0113", "ZL0114", "ZL0115", "ZL0120", "ZL0121",
                    "ZL0122", "ZL0123", "ZL0124",
                ],
                false,
            ),
        ] {
            let (board, _) = board(&router, &format!("/stations/ZBA/board?{query}")).await;
            assert_eq!(uids(&board), shown, "{query}");
            assert_eq!(board["hasMore"], more, "{query}");
        }
    }

    /// The arrivals board shares its rows the same way, across midnight too.
    #[sqlx::test(migrator = "ds_store::migrate::MIGRATOR")]
    #[ignore = "needs DATABASE_URL (a role that can create databases)"]
    async fn late_arrivals_leave_room_for_upcoming_ones(pool: PgPool) {
        let _now = crate::routes::pin_london_now_for_tests(london("2099-11-05T00:10:00Z"));
        station(&pool).await;
        for (uid, wta, forecast) in [
            ("ZL0130", "22:00", "00:20"),
            ("ZL0131", "22:30", "00:40"),
            ("ZL0132", "23:00", "00:30"),
        ] {
            arriving(&pool, DATE, &Arriving::ends(uid, &format!("{wta}:00"))).await;
            let call = Darwin {
                wta,
                arrival_forecast: Some(forecast),
                ..Darwin::default()
            };
            darwin(&pool, DATE, uid, "", call).await;
        }
        for (uid, wta) in [
            ("ZL0140", "00:20:00"),
            ("ZL0141", "00:30:00"),
            ("ZL0142", "00:40:00"),
        ] {
            arriving(&pool, "2099-11-05", &Arriving::ends(uid, wta)).await;
        }
        let router = router(pool, enabled(&[]));
        let (board, _) = board(&router, "/stations/ZBA/board?board=arrivals&limit=4").await;
        assert_eq!(arrivals(&board), ["ZL0130", "ZL0132", "ZL0140", "ZL0141"]);
        assert_eq!(board["hasMore"], true);
    }

    /// After midnight the late trains can be of two service dates: which is
    /// expected first is by the board's clock, not each date's own.
    #[sqlx::test(migrator = "ds_store::migrate::MIGRATOR")]
    #[ignore = "needs DATABASE_URL (a role that can create databases)"]
    async fn late_trains_of_two_dates_compare_on_the_boards_clock(pool: PgPool) {
        let _now = crate::routes::pin_london_now_for_tests(london("2099-11-05T01:00:00Z"));
        station(&pool).await;
        for (day, uid, booked, forecast) in [
            (DATE, "ZL0150", "23:30", "01:05"),
            ("2099-11-05", "ZL0151", "00:30", "01:30"),
        ] {
            timetable(&pool, day, uid, &format!("{booked}:00"), 0, None, None).await;
            darwin(&pool, day, uid, booked, expected(forecast)).await;
        }
        for (uid, booked) in [("ZL0152", "01:10:00"), ("ZL0153", "01:20:00")] {
            timetable(&pool, "2099-11-05", uid, booked, 0, None, None).await;
        }
        let router = router(pool, enabled(&[]));
        for (limit, shown) in [(1, &["ZL0150"][..]), (2, &["ZL0150", "ZL0152"])] {
            let (board, _) = board(&router, &format!("/stations/ZBA/board?limit={limit}")).await;
            assert_eq!(uids(&board), shown, "{limit}");
            assert_eq!(board["hasMore"], true, "{limit}");
        }
    }

    /// A single row goes to a late train only when it has an expected time.
    #[sqlx::test(migrator = "ds_store::migrate::MIGRATOR")]
    #[ignore = "needs DATABASE_URL (a role that can create databases)"]
    async fn a_single_row_is_the_next_train_unless_a_late_one_has_a_time(pool: PgPool) {
        let _now = crate::routes::pin_london_now_for_tests(london("2099-11-04T10:16:00Z"));
        station(&pool).await;
        timetable(&pool, DATE, "ZL0160", "10:05:00", 0, None, None).await;
        timetable(&pool, DATE, "ZL0161", "10:20:00", 0, None, None).await;
        let router = router(pool.clone(), enabled(&[]));
        let (one, _) = board(&router, "/stations/ZBA/board?limit=1").await;
        assert_eq!(uids(&one), ["ZL0161"]);
        assert_eq!(one["hasMore"], true);
        darwin(&pool, DATE, "ZL0160", "10:05", expected("10:30")).await;
        let (one, _) = board(&router, "/stations/ZBA/board?limit=1").await;
        assert_eq!(uids(&one), ["ZL0160"]);
    }

    /// Just after midnight the trains booked before it are still there: the
    /// late ones, and the booked-only ones for their 15 minutes.
    #[sqlx::test(migrator = "ds_store::migrate::MIGRATOR")]
    #[ignore = "needs DATABASE_URL (a role that can create databases)"]
    async fn the_board_after_midnight_keeps_late_trains_booked_before_it(pool: PgPool) {
        let _now = crate::routes::pin_london_now_for_tests(london("2099-11-05T00:05:00Z"));
        station(&pool).await;
        for (uid, booked, forecast) in [
            ("ZL0020", "23:55", "00:20"),
            ("ZL0021", "22:00", "00:30"),
            ("ZL0022", "23:52", "23:52"),
        ] {
            timetable(&pool, DATE, uid, &format!("{booked}:00"), 0, None, None).await;
            darwin(&pool, DATE, uid, booked, expected(forecast)).await;
        }
        timetable(&pool, DATE, "ZL0023", "23:50:00", 0, None, None).await;
        timetable(&pool, DATE, "ZL0024", "23:49:00", 0, None, None).await;
        timetable(&pool, "2099-11-05", "ZL0025", "00:10:00", 0, None, None).await;
        let router = router(pool, enabled(&[]));
        let (today, _) = board(&router, "/stations/ZBA/board?limit=30").await;
        assert_eq!(uids(&today), ["ZL0021", "ZL0023", "ZL0020", "ZL0025"]);
        let late = row(&today, "ZL0020");
        assert_eq!(late["serviceDate"], DATE);
        assert_eq!(late["dayOffset"], 0);
        assert_eq!(late["expected"], "00:20");
        assert_eq!(late["expectedDayOffset"], 1);
        assert_eq!(late["delayMinutes"], 25);
        assert_eq!(row(&today, "ZL0023")["status"], "booked");
        // The board of the date they belong to has them too.
        let (before, _) = board(&router, "/stations/ZBA/board?date=2099-11-04").await;
        assert_eq!(uids(&before), ["ZL0021", "ZL0023", "ZL0020"]);
    }

    /// Hours after midnight, the previous date's trains booked either side
    /// of it are still found.
    #[sqlx::test(migrator = "ds_store::migrate::MIGRATOR")]
    #[ignore = "needs DATABASE_URL (a role that can create databases)"]
    async fn a_previous_dates_train_hours_late_stays(pool: PgPool) {
        let _now = crate::routes::pin_london_now_for_tests(london("2099-11-05T02:00:00Z"));
        station(&pool).await;
        timetable(&pool, DATE, "ZL0030", "23:30:00", 0, None, None).await;
        darwin(&pool, DATE, "ZL0030", "23:30", expected("02:10")).await;
        timetable(&pool, DATE, "ZL0031", "00:30:00", 1, None, None).await;
        darwin(&pool, DATE, "ZL0031", "00:30", expected("02:20")).await;
        timetable(&pool, DATE, "ZL0032", "00:40:00", 1, None, None).await;
        timetable(&pool, "2099-11-05", "ZL0033", "03:00:00", 0, None, None).await;
        let router = router(pool, enabled(&[]));
        let (board, _) = board(&router, "/stations/ZBA/board").await;
        assert_eq!(uids(&board), ["ZL0030", "ZL0031", "ZL0033"]);
        assert_eq!(row(&board, "ZL0031")["dayOffset"], 1);
        assert_eq!(row(&board, "ZL0031")["delayMinutes"], 110);
    }

    /// The night the clocks go forward: 00:59 is followed by 02:00, and a
    /// late train from before the change is still on the board. In summer
    /// the board's clock is London's, not UTC's.
    #[sqlx::test(migrator = "ds_store::migrate::MIGRATOR")]
    #[ignore = "needs DATABASE_URL (a role that can create databases)"]
    async fn a_late_train_stays_across_the_clock_change(pool: PgPool) {
        // 02:05 BST, 65 minutes after midnight.
        let _now = crate::routes::pin_london_now_for_tests(london("2027-03-28T01:05:00Z"));
        station(&pool).await;
        timetable(&pool, "2027-03-27", "ZL0040", "23:50:00", 0, None, None).await;
        darwin(&pool, "2027-03-27", "ZL0040", "23:50", expected("02:20")).await;
        timetable(&pool, "2027-03-27", "ZL0041", "23:40:00", 0, None, None).await;
        darwin(&pool, "2027-03-27", "ZL0041", "23:40", expected("01:30")).await;
        timetable(&pool, "2027-03-28", "ZL0042", "02:30:00", 0, None, None).await;
        let router = router(pool, enabled(&[]));
        let (board, _) = board(&router, "/stations/ZBA/board").await;
        assert_eq!(uids(&board), ["ZL0040", "ZL0042"]);
        // 23:50 GMT to 02:20 BST is an hour and a half.
        assert_eq!(row(&board, "ZL0040")["expected"], "02:20");
        assert_eq!(row(&board, "ZL0040")["delayMinutes"], 90);
    }

    /// A train Darwin has seen later in its run, or has closed, has left,
    /// whatever the last forecast here says. Only a report from after this
    /// call in the same run counts: not the visit before of a train that
    /// calls twice, nor the start of a service over 12 hours long.
    #[sqlx::test(migrator = "ds_store::migrate::MIGRATOR")]
    #[ignore = "needs DATABASE_URL (a role that can create databases)"]
    async fn a_train_seen_further_on_has_left_whatever_its_forecast(pool: PgPool) {
        const BEFORE: &str = "2099-11-03";
        let _now = crate::routes::pin_london_now_for_tests(ten_oclock());
        station(&pool).await;
        for (uid, booked, forecast) in [
            ("ZL0100", "10:00", "10:20"),
            ("ZL0101", "10:05", "10:21"),
            ("ZL0102", "09:30", "10:10"),
        ] {
            timetable(&pool, DATE, uid, &format!("{booked}:00"), 0, None, None).await;
            darwin(&pool, DATE, uid, booked, expected(forecast)).await;
        }
        let seen = async |uid: &str, date: &str| {
            sqlx::query(
                "UPDATE darwin_calls SET departure_at = left(COALESCE(NULLIF(wta, ''), wtd), 5) \
                 WHERE tiploc = 'ZZZ1' AND rid = $1",
            )
            .bind(format!("{date}-{uid}"))
            .execute(&pool)
            .await
            .unwrap();
        };
        // Seen at the next stop.
        other_call(&pool, "ZL0100", "ZZZ1", "10:09:00", true, false).await;
        seen("ZL0100", DATE).await;
        sqlx::query("UPDATE darwin_services SET deactivated = true WHERE uid = 'ZL0101'")
            .execute(&pool)
            .await
            .unwrap();
        // Calls here at 09:30 and 10:30, and was seen between the two.
        sqlx::query(
            "INSERT INTO schedule_destination_departures \
                (service_date, destination_crs, scheduled, train_uid, origin_crs, \
                 public_departure, operator_atoc) \
             VALUES ($1, 'ZBB', '10:30', 'ZL0102', $2, '10:30', 'ZQ')",
        )
        .bind(date(DATE))
        .bind(CRS)
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO darwin_calls (rid, tiploc, wta, wtd, ptd, ssd, departure_et) \
             VALUES ($1, $2, '10:29', '10:30', '10:30', $3, '10:40')",
        )
        .bind(format!("{DATE}-ZL0102"))
        .bind(TIPLOC)
        .bind(date(DATE))
        .execute(&pool)
        .await
        .unwrap();
        other_call(&pool, "ZL0102", "ZZZ1", "10:00:00", true, false).await;
        seen("ZL0102", DATE).await;
        // Left at 21:00 the evening before, over 13 hours before it is here.
        timetable(&pool, BEFORE, "ZL0103", "10:35:00", 1, None, None).await;
        let long = Darwin {
            wta: "10:33",
            ..expected("10:45")
        };
        darwin(&pool, BEFORE, "ZL0103", "10:35", long).await;
        sqlx::query(
            "INSERT INTO darwin_calls (rid, tiploc, wtd, ptd, ssd) \
             VALUES ($1, 'ZZZ1', '21:00', '21:00', $2)",
        )
        .bind(format!("{BEFORE}-ZL0103"))
        .bind(date(BEFORE))
        .execute(&pool)
        .await
        .unwrap();
        seen("ZL0103", BEFORE).await;
        let router = router(pool, enabled(&[]));
        let (board, _) = board(&router, "/stations/ZBA/board").await;
        let on: Vec<(&str, &str)> = board["departures"]
            .as_array()
            .unwrap()
            .iter()
            .map(|d| {
                let text = |key: &str| d[key].as_str().unwrap();
                (text("uid"), text("expected"))
            })
            .collect();
        assert_eq!(on, [("ZL0102", "10:40"), ("ZL0103", "10:45")]);
    }

    /// Cancelled while running late: shown as cancelled until its forecast's
    /// hold is over, or for at least 30 minutes where its time was unknown,
    /// on both boards. Darwin closes such a service early, which does not end that.
    #[sqlx::test(migrator = "ds_store::migrate::MIGRATOR")]
    #[ignore = "needs DATABASE_URL (a role that can create databases)"]
    async fn a_late_train_that_is_cancelled_stays_as_cancelled(pool: PgPool) {
        let _now = crate::routes::pin_london_now_for_tests(ten_oclock());
        station(&pool).await;
        let cancelled = |call: Darwin<'static>| Darwin {
            cancelled: true,
            platform: Some("4"),
            ..call
        };
        for (uid, booked, call) in [
            // Last expected at 10:20, at 09:55, and by an unknown time
            // (booked 30 minutes ago, and 31).
            ("ZL0090", "09:20", cancelled(expected("10:20"))),
            ("ZL0091", "09:21", cancelled(expected("09:55"))),
            (
                "ZL0092",
                "09:30",
                cancelled(Darwin {
                    delayed: true,
                    ..Darwin::default()
                }),
            ),
            (
                "ZL0089",
                "09:29",
                cancelled(Darwin {
                    delayed: true,
                    ..Darwin::default()
                }),
            ),
            // It gets here and goes no further.
            ("ZL0093", "09:23", expected("10:10")),
            // Gone: over 5 minutes past the last forecast, never late.
            ("ZL0094", "09:24", cancelled(expected("09:54"))),
            ("ZL0095", "09:58", cancelled(expected("09:58"))),
            ("ZL0096", "09:59", cancelled(Darwin::default())),
            ("ZL0097", "10:05", cancelled(Darwin::default())),
        ] {
            timetable(&pool, DATE, uid, &format!("{booked}:00"), 0, None, None).await;
            darwin(&pool, DATE, uid, booked, call).await;
        }
        other_call(&pool, "ZL0093", "ZZZ1", "10:40:00", true, true).await;
        sqlx::query("UPDATE darwin_services SET deactivated = true WHERE uid = 'ZL0090'")
            .execute(&pool)
            .await
            .unwrap();
        for (uid, wta, forecast) in [("ZL0098", "09:30", "10:30"), ("ZL0099", "09:31", "09:54")] {
            arriving(&pool, DATE, &Arriving::ends(uid, &format!("{wta}:00"))).await;
            let call = Darwin {
                wta,
                arrival_forecast: Some(forecast),
                ..cancelled(Darwin::default())
            };
            darwin(&pool, DATE, uid, "", call).await;
        }
        let router = router(pool, enabled(&[]));
        let (departures, _) = board(&router, "/stations/ZBA/board?limit=30").await;
        assert_eq!(
            uids(&departures),
            ["ZL0090", "ZL0091", "ZL0093", "ZL0092", "ZL0097"]
        );
        for uid in uids(&departures) {
            let row = row(&departures, uid);
            assert_eq!(row["status"], "cancelled", "{uid}");
            assert_eq!(row["isCancelled"], true, "{uid}");
            assert_eq!(row["expected"], Value::Null, "{uid}");
            assert_eq!(row["delayMinutes"], Value::Null, "{uid}");
            assert_eq!(row["platform"], Value::Null, "{uid}");
        }
        let (board, _) = board(&router, "/stations/ZBA/board?board=arrivals&limit=30").await;
        assert_eq!(arrivals(&board), ["ZL0098"]);
        assert_eq!(arrival(&board, "ZL0098")["status"], "cancelled");
    }

    /// A cancelled train marked "delayed, time unknown" nearly always has a
    /// forecast too. It goes at the later of 5 minutes past the forecast and
    /// 30 minutes past its booked time, also across midnight.
    #[sqlx::test(migrator = "ds_store::migrate::MIGRATOR")]
    #[ignore = "needs DATABASE_URL (a role that can create databases)"]
    async fn a_cancelled_unknown_delay_goes_at_the_later_hold(pool: PgPool) {
        station(&pool).await;
        for (uid, booked, forecast) in [
            ("ZL0100", "10:00", "10:02"),
            ("ZL0101", "10:01", "10:40"),
            ("ZL0102", "23:50", "23:52"),
        ] {
            timetable(&pool, DATE, uid, &format!("{booked}:00"), 0, None, None).await;
            let call = Darwin {
                cancelled: true,
                delayed: true,
                ..expected(forecast)
            };
            darwin(&pool, DATE, uid, booked, call).await;
        }
        let router = router(pool, enabled(&[]));
        for (now, uid, there) in [
            // Past the forecast's hold, and the last minute of the 30.
            ("2099-11-04T10:08:00Z", "ZL0100", true),
            ("2099-11-04T10:30:00Z", "ZL0100", true),
            ("2099-11-04T10:31:00Z", "ZL0100", false),
            // The forecast's hold is the later one.
            ("2099-11-04T10:45:00Z", "ZL0101", true),
            ("2099-11-04T10:46:00Z", "ZL0101", false),
            // Booked before midnight.
            ("2099-11-05T00:20:00Z", "ZL0102", true),
            ("2099-11-05T00:21:00Z", "ZL0102", false),
        ] {
            let _now = crate::routes::pin_london_now_for_tests(london(now));
            let (board, _) = board(&router, "/stations/ZBA/board?limit=30").await;
            assert_eq!(uids(&board).contains(&uid), there, "{uid} at {now}");
            if there {
                let row = row(&board, uid);
                assert_eq!(row["status"], "cancelled", "{uid} at {now}");
                assert_eq!(row["expected"], Value::Null, "{uid} at {now}");
                assert_eq!(row["overdue"], false, "{uid} at {now}");
            }
        }
    }

    /// The clocks go back at 02:00 on 2027-10-31, so 01:00 to 01:59 comes
    /// twice, and Darwin's `HH:MM` does not say which. A train due in it
    /// with no report is dropped after its hold, reads as still to come in
    /// the second hour, and goes for good at the same minute; one that has
    /// left stays gone.
    #[sqlx::test(migrator = "ds_store::migrate::MIGRATOR")]
    #[ignore = "needs DATABASE_URL (a role that can create databases)"]
    async fn an_unreported_train_can_return_for_the_repeated_hour(pool: PgPool) {
        const NIGHT: &str = "2027-10-31";
        station(&pool).await;
        timetable(&pool, NIGHT, "ZL0045", "00:30:00", 0, None, None).await;
        darwin(&pool, NIGHT, "ZL0045", "00:30", expected("01:40")).await;
        timetable(&pool, NIGHT, "ZL0046", "00:31:00", 0, None, None).await;
        let left = Darwin {
            actual: Some("01:41"),
            ..expected("01:40")
        };
        darwin(&pool, NIGHT, "ZL0046", "00:31", left).await;
        timetable(&pool, NIGHT, "ZL0047", "04:00:00", 0, None, None).await;
        let router = router(pool, enabled(&[]));
        for (now, status) in [
            // 01:35, 01:45 and 01:46, before the change.
            ("2027-10-31T00:35:00Z", Some("delayed")),
            ("2027-10-31T00:45:00Z", Some("delayed")),
            ("2027-10-31T00:46:00Z", None),
            // 01:00, 01:45 and 01:46 again, then 02:00.
            ("2027-10-31T01:00:00Z", Some("delayed")),
            ("2027-10-31T01:45:00Z", Some("delayed")),
            ("2027-10-31T01:46:00Z", None),
            ("2027-10-31T02:00:00Z", None),
        ] {
            let _now = crate::routes::pin_london_now_for_tests(london(now));
            let (board, _) = board(&router, "/stations/ZBA/board").await;
            let mut on = vec!["ZL0047"];
            if let Some(status) = status {
                on.insert(0, "ZL0045");
                assert_eq!(uids(&board), on, "{now}");
                assert_eq!(row(&board, "ZL0045")["status"], status, "{now}");
            }
            assert_eq!(uids(&board), on, "{now}");
        }
    }

    /// Past its expected minute with no actual time, a train is held for
    /// five minutes, never `onTime` and with no expected time, unless
    /// Darwin has seen it further on or closed it.
    #[sqlx::test(migrator = "ds_store::migrate::MIGRATOR")]
    #[ignore = "needs DATABASE_URL (a role that can create databases)"]
    async fn an_overdue_train_with_no_report_is_held_briefly(pool: PgPool) {
        let _now = crate::routes::pin_london_now_for_tests(ten_oclock());
        station(&pool).await;
        for (uid, booked, forecast) in [
            ("ZL0050", "09:54", "09:54"),
            ("ZL0051", "09:55", "09:55"),
            ("ZL0052", "09:20", "09:58"),
            ("ZL0053", "09:57", "09:57"),
            ("ZL0054", "09:58", "09:58"),
            ("ZL0055", "10:00", "10:00"),
        ] {
            timetable(&pool, DATE, uid, &format!("{booked}:00"), 0, None, None).await;
            darwin(&pool, DATE, uid, booked, expected(forecast)).await;
        }
        timetable(&pool, DATE, "ZL0056", "09:56:00", 0, None, None).await;
        // Passed a later point, though nothing was reported here.
        other_call(&pool, "ZL0053", "ZZZ1", "09:59:00", false, false).await;
        sqlx::query("UPDATE darwin_calls SET pass_at = '09:59' WHERE tiploc = 'ZZZ1' AND rid = $1")
            .bind(format!("{DATE}-ZL0053"))
            .execute(&pool)
            .await
            .unwrap();
        sqlx::query("UPDATE darwin_services SET deactivated = true WHERE uid = 'ZL0054'")
            .execute(&pool)
            .await
            .unwrap();
        let router = router(pool, enabled(&[]));
        let (board, _) = board(&router, "/stations/ZBA/board").await;
        assert_eq!(uids(&board), ["ZL0052", "ZL0051", "ZL0056", "ZL0055"]);
        for (uid, status) in [("ZL0051", "booked"), ("ZL0052", "delayed")] {
            let held = row(&board, uid);
            assert_eq!(held["status"], status, "{uid}");
            assert_eq!(held["expected"], Value::Null, "{uid}");
            assert_eq!(held["expectedDayOffset"], Value::Null, "{uid}");
            assert_eq!(held["delayMinutes"], Value::Null, "{uid}");
            assert_eq!(held["overdue"], true, "{uid}");
        }
        // `booked` for want of any live data is not overdue.
        assert_eq!(row(&board, "ZL0056")["status"], "booked");
        assert_eq!(row(&board, "ZL0056")["overdue"], false);
        assert_eq!(row(&board, "ZL0055")["overdue"], false);
        assert_eq!(row(&board, "ZL0055")["status"], "onTime");
        assert_eq!(row(&board, "ZL0055")["expected"], "10:00");
    }

    /// A train that calls twice: the visit it has made is gone, the late one
    /// it has still to make is there, and the other way round.
    #[sqlx::test(migrator = "ds_store::migrate::MIGRATOR")]
    #[ignore = "needs DATABASE_URL (a role that can create databases)"]
    async fn each_visit_of_a_late_train_is_judged_on_its_own(pool: PgPool) {
        let _now = crate::routes::pin_london_now_for_tests(ten_oclock());
        station(&pool).await;
        for (uid, first_actual) in [("ZL0060", Some("08:05")), ("ZL0061", None)] {
            timetable(&pool, DATE, uid, "08:00:00", 0, None, None).await;
            sqlx::query(
                "INSERT INTO schedule_destination_departures \
                    (service_date, destination_crs, scheduled, train_uid, origin_crs, \
                     public_departure, operator_atoc) \
                 VALUES ($1, 'ZBB', '09:30', $2, $3, '09:30', 'ZQ')",
            )
            .bind(date(DATE))
            .bind(uid)
            .bind(CRS)
            .execute(&pool)
            .await
            .unwrap();
            let first = Darwin {
                actual: first_actual,
                ..expected("10:20")
            };
            darwin(&pool, DATE, uid, "08:00", first).await;
            sqlx::query(
                "INSERT INTO darwin_calls (rid, tiploc, wtd, ptd, ssd, departure_et) \
                 VALUES ($1, $2, '09:30', '09:30', $3, '10:40')",
            )
            .bind(format!("{DATE}-{uid}"))
            .bind(TIPLOC)
            .bind(date(DATE))
            .execute(&pool)
            .await
            .unwrap();
        }
        let router = router(pool, enabled(&[]));
        let (board, _) = board(&router, "/stations/ZBA/board").await;
        let visits: Vec<(&str, &str)> = board["departures"]
            .as_array()
            .unwrap()
            .iter()
            .map(|d| (d["uid"].as_str().unwrap(), d["scheduled"].as_str().unwrap()))
            .collect();
        assert_eq!(
            visits,
            [
                ("ZL0061", "08:00"),
                ("ZL0060", "09:30"),
                ("ZL0061", "09:30")
            ]
        );
    }

    #[sqlx::test(migrator = "ds_store::migrate::MIGRATOR")]
    #[ignore = "needs DATABASE_URL (a role that can create databases)"]
    async fn a_group_board_keeps_its_members_late_trains(pool: PgPool) {
        let _now = crate::routes::pin_london_now_for_tests(ten_oclock());
        let _groups = GroupsGuard::hold(zed_groups());
        seed_zed_group(&pool).await;
        group_departure(&pool, "ZG0009", "ZGB", "ZGBTIP", "09:00:00", None).await;
        group_darwin(&pool, "ZG0009", "ZGBTIP", "09:00", "7").await;
        sqlx::query("UPDATE darwin_calls SET departure_et = '10:30' WHERE rid = $1")
            .bind(format!("{DATE}-ZG0009"))
            .execute(&pool)
            .await
            .unwrap();
        let router = router(pool, enabled(&[]));
        for (crs, first) in [("ZGA", "ZG0009"), ("ZGB", "ZG0009")] {
            let (board, _) = board(&router, &format!("/stations/{crs}/board?limit=30")).await;
            assert_eq!(uids(&board)[0], first, "{crs}");
            assert_eq!(uids(&board).iter().filter(|u| **u == first).count(), 1);
            assert_eq!(row(&board, first)["stationCrs"], "ZGB");
        }
    }

    /// The arrivals board keeps late trains the same way: a through call, a
    /// long stop, a train that ends here, and one from before midnight.
    #[sqlx::test(migrator = "ds_store::migrate::MIGRATOR")]
    #[ignore = "needs DATABASE_URL (a role that can create databases)"]
    async fn a_late_arrival_stays_until_it_arrives(pool: PgPool) {
        let _now = crate::routes::pin_london_now_for_tests(london("2099-11-05T00:10:00Z"));
        station(&pool).await;
        let due = |wta: &'static str, at: &'static str| Darwin {
            wta,
            arrival_forecast: Some(at),
            ..Darwin::default()
        };
        for (train, wtd, call) in [
            (
                Arriving::calls("ZL0070", "22:00:00", "22:02:00"),
                "22:02",
                due("22:00", "00:40"),
            ),
            (
                Arriving::calls("ZL0071", "22:10:00", "23:20:00"),
                "23:20",
                due("22:10", "00:50"),
            ),
            (
                Arriving::ends("ZL0072", "23:50:00"),
                "",
                due("23:50", "00:20"),
            ),
            // Arrived; never reported; cancelled and past its forecast.
            (
                Arriving::ends("ZL0073", "23:00:00"),
                "",
                Darwin {
                    arrival_actual: Some("00:01"),
                    ..due("23:00", "00:01")
                },
            ),
            (
                Arriving::ends("ZL0074", "23:10:00"),
                "",
                due("23:10", "23:15"),
            ),
            (
                Arriving::ends("ZL0075", "23:20:00"),
                "",
                Darwin {
                    cancelled: true,
                    ..due("23:20", "00:04")
                },
            ),
            // Due 3 minutes ago: held, but not once it has left again.
            (
                Arriving::ends("ZL0076", "23:58:00"),
                "",
                due("23:58", "00:07"),
            ),
            (
                Arriving::calls("ZL0077", "23:57:00", "23:59:00"),
                "23:59",
                Darwin {
                    actual: Some("00:09"),
                    ..due("23:57", "00:07")
                },
            ),
        ] {
            arriving(&pool, DATE, &train).await;
            darwin(&pool, DATE, train.uid, wtd, call).await;
        }
        // Booked only: 15 minutes, across midnight too.
        arriving(&pool, DATE, &Arriving::ends("ZL0078", "23:56:00")).await;
        arriving(&pool, DATE, &Arriving::ends("ZL0079", "23:54:00")).await;
        arriving(&pool, "2099-11-05", &Arriving::ends("ZL0080", "00:41:00")).await;
        let router = router(pool, enabled(&[]));
        let (board, _) = board(&router, "/stations/ZBA/board?board=arrivals&limit=30").await;
        assert_eq!(
            arrivals(&board),
            ["ZL0070", "ZL0071", "ZL0072", "ZL0078", "ZL0076", "ZL0080"]
        );
        let late = arrival(&board, "ZL0072");
        assert_eq!(late["delayMinutes"], 30);
        assert_eq!(late["expectedDayOffset"], 1);
        assert_eq!(late["terminates"], true);
        let held = arrival(&board, "ZL0076");
        assert_eq!(held["status"], "delayed");
        assert_eq!(held["expected"], Value::Null);
    }

    #[sqlx::test(migrator = "ds_store::migrate::MIGRATOR")]
    #[ignore = "needs DATABASE_URL (a role that can create databases)"]
    async fn just_after_midnight_the_arrivals_board_has_the_previous_days_trains(pool: PgPool) {
        // 00:20 London on 2099-11-05.
        let _now = crate::routes::pin_london_now_for_tests(
            Utc.with_ymd_and_hms(2099, 11, 5, 0, 20, 0).unwrap(),
        );
        station(&pool).await;
        // Service date 11-04's train ending here at 00:30 on day 1, 4 late.
        arriving(
            &pool,
            "2099-11-04",
            &Arriving {
                day_offset: 1,
                booked_platform: Some("3"),
                ..Arriving::ends("ZA0020", "00:30:00")
            },
        )
        .await;
        darwin(
            &pool,
            "2099-11-04",
            "ZA0020",
            "",
            Darwin {
                wta: "00:30",
                platform: Some("3"),
                confirmed: true,
                arrival_forecast: Some("00:34"),
                ..Darwin::default()
            },
        )
        .await;
        // Service date 11-04's train that arrived at 23:50: long gone.
        arriving(&pool, "2099-11-04", &Arriving::ends("ZA0022", "23:50:00")).await;
        // Today's through train at 00:40.
        arriving(
            &pool,
            "2099-11-05",
            &Arriving {
                booked_platform: Some("5"),
                ..Arriving::calls("ZA0021", "00:40:00", "00:41:00")
            },
        )
        .await;
        let router = router(pool, enabled(&[]));
        let (board, _) = board(&router, "/stations/ZBA/board?board=arrivals").await;
        assert_eq!(board["serviceDate"], "2099-11-05");
        assert_eq!(arrivals(&board), ["ZA0020", "ZA0021"]);
        let late = arrival(&board, "ZA0020");
        assert_eq!(late["serviceDate"], "2099-11-04");
        assert_eq!(late["scheduled"], "00:30");
        assert_eq!(late["dayOffset"], 1);
        assert_eq!(late["expected"], "00:34");
        assert_eq!(late["expectedDayOffset"], 1);
        assert_eq!(late["status"], "delayed");
        assert_eq!(late["terminates"], true);
        assert_eq!(late["platformStatus"], "confirmed");
        assert_eq!(arrival(&board, "ZA0021")["dayOffset"], 0);
    }

    /// A turnaround: `uid` is formed by `prev_uid`, at [`TIPLOC`].
    async fn turnaround(pool: &PgPool, uid: &str, prev_uid: &str, link: &str) {
        sqlx::query(
            "INSERT INTO schedule_turnarounds \
                (service_date, uid, prev_service_date, prev_uid, booked_turnaround_minutes, \
                 link, origin_tiploc, platform, departs_at) \
             VALUES ($1, $2, $1, $3, 30, $4, $5, NULL, $6)",
        )
        .bind(date(DATE))
        .bind(uid)
        .bind(prev_uid)
        .bind(link)
        .bind(TIPLOC)
        .bind(ten_oclock() + chrono::Duration::minutes(30))
        .execute(pool)
        .await
        .unwrap();
    }

    /// The inbound working's Darwin arrival call here.
    async fn inbound(pool: &PgPool, prev_uid: &str, call: Darwin<'_>) {
        darwin(
            pool,
            DATE,
            prev_uid,
            "",
            Darwin {
                wta: "10:20",
                ..call
            },
        )
        .await;
    }

    #[sqlx::test(migrator = "ds_store::migrate::MIGRATOR")]
    #[ignore = "needs DATABASE_URL (a role that can create databases)"]
    async fn a_terminus_departure_is_likely_to_leave_from_its_inbound_platform(pool: PgPool) {
        let _now = crate::routes::pin_london_now_for_tests(ten_oclock());
        station(&pool).await;
        // Darwin hides the outbound platform (and "9Z" must never appear);
        // the unit arrives at platform 12 (confirmed), the timetable says 3B.
        timetable(&pool, DATE, "ZB0040", "10:30:00", 0, None, Some("3B")).await;
        darwin(
            &pool,
            DATE,
            "ZB0040",
            "10:30",
            Darwin {
                platform: Some("9Z"),
                platform_suppressed: true,
                ..Darwin::default()
            },
        )
        .await;
        turnaround(&pool, "ZB0040", "ZB0140", "association").await;
        inbound(
            &pool,
            "ZB0140",
            Darwin {
                platform: Some("12"),
                confirmed: true,
                ..Darwin::default()
            },
        )
        .await;
        // No Darwin call at all for the outbound; the inbound is expected at 11.
        timetable(&pool, DATE, "ZB0041", "10:35:00", 0, None, Some("3E")).await;
        turnaround(&pool, "ZB0041", "ZB0141", "inferred").await;
        inbound(
            &pool,
            "ZB0141",
            Darwin {
                platform: Some("11"),
                ..Darwin::default()
            },
        )
        .await;
        // The inbound's arrival platform is hidden: not a source (not even
        // as a hint), so the booked prediction is all there is.
        timetable(&pool, DATE, "ZB0042", "10:40:00", 0, None, Some("3F")).await;
        turnaround(&pool, "ZB0042", "ZB0142", "association").await;
        inbound(
            &pool,
            "ZB0142",
            Darwin {
                platform: Some("8Q"),
                confirmed: true,
                platform_suppressed: true,
                ..Darwin::default()
            },
        )
        .await;
        // The inbound's location is suppressed too.
        timetable(&pool, DATE, "ZB0043", "10:45:00", 0, None, None).await;
        turnaround(&pool, "ZB0043", "ZB0143", "association").await;
        inbound(
            &pool,
            "ZB0143",
            Darwin {
                platform: Some("8R"),
                location_suppressed: true,
                ..Darwin::default()
            },
        )
        .await;
        // The inbound is cancelled: the unit is not coming.
        timetable(&pool, DATE, "ZB0044", "10:50:00", 0, None, None).await;
        turnaround(&pool, "ZB0044", "ZB0144", "association").await;
        inbound(
            &pool,
            "ZB0144",
            Darwin {
                platform: Some("8S"),
                cancelled: true,
                ..Darwin::default()
            },
        )
        .await;
        // A cancelled outbound gets no platform, whatever its inbound says.
        timetable(&pool, DATE, "ZB0045", "10:55:00", 0, None, Some("2")).await;
        darwin(
            &pool,
            DATE,
            "ZB0045",
            "10:55",
            Darwin {
                cancelled: true,
                ..Darwin::default()
            },
        )
        .await;
        turnaround(&pool, "ZB0045", "ZB0145", "association").await;
        inbound(
            &pool,
            "ZB0145",
            Darwin {
                platform: Some("10"),
                confirmed: true,
                ..Darwin::default()
            },
        )
        .await;
        // The outbound's own public Darwin platform beats its inbound.
        timetable(&pool, DATE, "ZB0046", "11:00:00", 0, None, Some("2")).await;
        darwin(
            &pool,
            DATE,
            "ZB0046",
            "11:00",
            Darwin {
                platform: Some("6"),
                confirmed: true,
                ..Darwin::default()
            },
        )
        .await;
        turnaround(&pool, "ZB0046", "ZB0146", "association").await;
        inbound(
            &pool,
            "ZB0146",
            Darwin {
                platform: Some("10"),
                confirmed: true,
                ..Darwin::default()
            },
        )
        .await;

        let router = router(pool, enabled(&["ZBA"]));
        let (board, text) = board(&router, "/stations/ZBA/board?limit=30").await;
        // No suppressed platform string reaches the body.
        for hidden in ["9Z", "8Q", "8R", "8S"] {
            assert!(!text.contains(hidden), "{hidden} leaked: {text}");
        }
        let hidden_outbound = row(&board, "ZB0040");
        assert_eq!(hidden_outbound["platform"], "12");
        assert_eq!(hidden_outbound["platformStatus"], "likely");
        assert_eq!(hidden_outbound["platformBasis"], "inbound");
        let no_darwin = row(&board, "ZB0041");
        assert_eq!(no_darwin["platform"], "11");
        assert_eq!(no_darwin["platformStatus"], "likely");
        assert_eq!(no_darwin["platformBasis"], "inbound");
        // A hidden inbound arrival is not a source.
        let hidden_inbound = row(&board, "ZB0042");
        assert_eq!(hidden_inbound["platform"], "3F");
        assert_eq!(hidden_inbound["platformBasis"], "booked");
        for uid in ["ZB0043", "ZB0044"] {
            let departure = row(&board, uid);
            assert_eq!(departure["platform"], Value::Null, "{uid}");
            assert_eq!(departure["platformStatus"], "toBeAnnounced", "{uid}");
        }
        let cancelled = row(&board, "ZB0045");
        assert_eq!(cancelled["platform"], Value::Null);
        assert_eq!(cancelled["platformStatus"], "none");
        let announced = row(&board, "ZB0046");
        assert_eq!(announced["platform"], "6");
        assert_eq!(announced["platformStatus"], "confirmed");
        assert_eq!(announced["platformBasis"], Value::Null);
    }

    /// Outside the list the inbound still predicts, and with no hidden call
    /// the timetable platform stays `booked`.
    #[sqlx::test(migrator = "ds_store::migrate::MIGRATOR")]
    #[ignore = "needs DATABASE_URL (a role that can create databases)"]
    async fn the_inbound_platform_predicts_at_any_station_and_booked_stays_booked(pool: PgPool) {
        let _now = crate::routes::pin_london_now_for_tests(ten_oclock());
        station(&pool).await;
        timetable(&pool, DATE, "ZB0050", "10:30:00", 0, None, Some("3")).await;
        turnaround(&pool, "ZB0050", "ZB0150", "association").await;
        inbound(
            &pool,
            "ZB0150",
            Darwin {
                platform: Some("2"),
                ..Darwin::default()
            },
        )
        .await;
        timetable(&pool, DATE, "ZB0051", "10:35:00", 0, None, Some("4")).await;
        let router = router(pool, enabled(&[]));
        let (board, _) = board(&router, "/stations/ZBA/board").await;
        let predicted = row(&board, "ZB0050");
        assert_eq!(predicted["platform"], "2");
        assert_eq!(predicted["platformStatus"], "likely");
        assert_eq!(predicted["platformBasis"], "inbound");
        let booked = row(&board, "ZB0051");
        assert_eq!(booked["platform"], "4");
        assert_eq!(booked["platformStatus"], "booked");
        assert_eq!(booked["platformBasis"], Value::Null);
    }

    /// A live Darwin association: `main_uid` forms `assoc_uid` at [`TIPLOC`]
    /// (the arrival is at 10:20, the departure at `assoc_wtd`).
    async fn association(
        pool: &PgPool,
        category: &str,
        main_uid: &str,
        assoc_uid: &str,
        assoc_wtd: &str,
        cancelled: bool,
        message_minute: i32,
    ) {
        sqlx::query(
            "INSERT INTO darwin_associations \
                (main_rid, assoc_rid, tiploc, category, is_cancelled, main_wta, assoc_wtd, \
                 main_ssd, message_ts) \
             VALUES ($1, $2, $3, $4, $5, '10:20', $6::time, $7, \
                     '2099-11-04T09:00:00Z'::timestamptz + make_interval(mins => $8))",
        )
        .bind(format!("{DATE}-{main_uid}"))
        .bind(format!("{DATE}-{assoc_uid}"))
        .bind(TIPLOC)
        .bind(category)
        .bind(cancelled)
        .bind(assoc_wtd)
        .bind(date(DATE))
        .bind(message_minute)
        .execute(pool)
        .await
        .unwrap();
    }

    /// An outbound with a Darwin call but no public platform yet (`hidden`:
    /// Darwin flags the platform string it does hold as suppressed).
    async fn unannounced(pool: &PgPool, uid: &str, wtd: &str, hidden: Option<&str>) {
        darwin(
            pool,
            DATE,
            uid,
            wtd,
            Darwin {
                platform: hidden,
                platform_suppressed: hidden.is_some(),
                ..Darwin::default()
            },
        )
        .await;
    }

    /// DS-914: the unit that forms a service, by Darwin's live next-working
    /// association. The case matrix: no timetable link, a different
    /// platform from the timetable's, a link the timetable has wrongly, a
    /// hidden or cancelled arrival, a cancelled or deleted association, two
    /// links (the newest wins), a join (not read) and an announced platform
    /// (beats it). Off and shadow serve the timetable's answer.
    #[sqlx::test(migrator = "ds_store::migrate::MIGRATOR")]
    #[ignore = "needs DATABASE_URL (a role that can create databases)"]
    async fn a_darwin_association_names_the_unit_that_forms_a_service(pool: PgPool) {
        use crate::data::station_board::DarwinTurnaround;
        let _now = crate::routes::pin_london_now_for_tests(ten_oclock());
        station(&pool).await;
        let arrives = |platform: &'static str| Darwin {
            platform: Some(platform),
            ..Darwin::default()
        };
        // 1. No timetable link: the unit arrives at 9 (a different platform
        // from the booked 12), and stays in its platform.
        timetable(&pool, DATE, "ZB0060", "10:30:00", 0, None, Some("12")).await;
        unannounced(&pool, "ZB0060", "10:30", Some("9Z")).await;
        inbound(&pool, "ZB0160", arrives("9")).await;
        association(&pool, "NP", "ZB0160", "ZB0060", "10:30", false, 0).await;
        // 2. The timetable's inferred link names another unit (platform 4):
        // Darwin's live link (platform 12) wins when the switch is on.
        timetable(&pool, DATE, "ZB0061", "10:35:00", 0, None, Some("4")).await;
        unannounced(&pool, "ZB0061", "10:35", None).await;
        turnaround(&pool, "ZB0061", "ZB0161", "inferred").await;
        inbound(&pool, "ZB0161", arrives("4")).await;
        inbound(&pool, "ZB0261", arrives("12")).await;
        association(&pool, "NP", "ZB0261", "ZB0061", "10:35", false, 0).await;
        // 3. The unit's arrival platform is hidden: never a source.
        timetable(&pool, DATE, "ZB0062", "10:40:00", 0, None, None).await;
        unannounced(&pool, "ZB0062", "10:40", None).await;
        inbound(
            &pool,
            "ZB0162",
            Darwin {
                platform: Some("8Q"),
                platform_suppressed: true,
                ..Darwin::default()
            },
        )
        .await;
        association(&pool, "NP", "ZB0162", "ZB0062", "10:40", false, 0).await;
        // 4. A cancelled association, and 5. a deleted-by-cancel arrival.
        timetable(&pool, DATE, "ZB0063", "10:45:00", 0, None, None).await;
        unannounced(&pool, "ZB0063", "10:45", None).await;
        inbound(&pool, "ZB0163", arrives("7")).await;
        association(&pool, "NP", "ZB0163", "ZB0063", "10:45", true, 0).await;
        timetable(&pool, DATE, "ZB0064", "10:50:00", 0, None, None).await;
        unannounced(&pool, "ZB0064", "10:50", None).await;
        inbound(
            &pool,
            "ZB0164",
            Darwin {
                platform: Some("6"),
                cancelled: true,
                ..Darwin::default()
            },
        )
        .await;
        association(&pool, "NP", "ZB0164", "ZB0064", "10:50", false, 0).await;
        // 6. Two live links: the newest message wins.
        timetable(&pool, DATE, "ZB0065", "10:55:00", 0, None, None).await;
        unannounced(&pool, "ZB0065", "10:55", None).await;
        inbound(&pool, "ZB0165", arrives("1")).await;
        inbound(&pool, "ZB0265", arrives("2")).await;
        association(&pool, "NP", "ZB0165", "ZB0065", "10:55", false, 0).await;
        association(&pool, "NP", "ZB0265", "ZB0065", "10:55", false, 5).await;
        // 7. A join is not read.
        timetable(&pool, DATE, "ZB0066", "11:00:00", 0, None, None).await;
        unannounced(&pool, "ZB0066", "11:00", None).await;
        inbound(&pool, "ZB0166", arrives("3")).await;
        association(&pool, "JJ", "ZB0166", "ZB0066", "11:00", false, 0).await;
        // 8. Its own public platform beats the unit's.
        timetable(&pool, DATE, "ZB0067", "11:05:00", 0, None, Some("5")).await;
        darwin(
            &pool,
            DATE,
            "ZB0067",
            "11:05",
            Darwin {
                platform: Some("6"),
                confirmed: true,
                ..Darwin::default()
            },
        )
        .await;
        inbound(&pool, "ZB0167", arrives("10")).await;
        association(&pool, "NP", "ZB0167", "ZB0067", "11:05", false, 0).await;

        // The live read agrees with ds-core's view where both have a link.
        let in_view: std::collections::BTreeMap<String, String> =
            sqlx::query_as::<_, (String, String)>(
                "SELECT uid, prev_uid FROM darwin_previous_workings WHERE service_date = $1",
            )
            .bind(date(DATE))
            .fetch_all(&pool)
            .await
            .unwrap()
            .into_iter()
            .collect();
        let uids: Vec<String> = [
            "ZB0060", "ZB0061", "ZB0062", "ZB0063", "ZB0064", "ZB0065", "ZB0066", "ZB0067",
        ]
        .iter()
        .map(|u| (*u).to_string())
        .collect();
        let dates = vec![date(DATE); uids.len()];
        let read: std::collections::BTreeMap<String, String> =
            sqlx::query_as::<_, (String, String)>(&format!(
                "SELECT uid, prev_uid FROM ({}) q",
                station_board::DARWIN_TURNAROUND_SQL
            ))
            .bind(&uids)
            .bind(&dates)
            .bind(vec![TIPLOC.to_string()])
            .fetch_all(&pool)
            .await
            .unwrap()
            .into_iter()
            .collect();
        assert_eq!(read, in_view);
        assert_eq!(read["ZB0065"], "ZB0265");
        assert!(!read.contains_key("ZB0063") && !read.contains_key("ZB0066"));

        let with = |mode| Settings {
            darwin_turnaround: mode,
            ..enabled(&["ZBA"])
        };
        let on = router(pool.clone(), with(DarwinTurnaround::On));
        let (served, text) = board(&on, "/stations/ZBA/board?limit=30").await;
        for hidden in ["9Z", "8Q"] {
            assert!(!text.contains(hidden), "{hidden} leaked: {text}");
        }
        let unit = row(&served, "ZB0060");
        assert_eq!(unit["platform"], "9");
        assert_eq!(unit["platformStatus"], "likely");
        assert_eq!(unit["platformBasis"], "inbound");
        let changed = row(&served, "ZB0061");
        assert_eq!(changed["platform"], "12");
        assert_eq!(changed["platformStatus"], "likely");
        // A hidden or cancelled arrival, a cancelled link and a join: nothing.
        for uid in ["ZB0062", "ZB0063", "ZB0064", "ZB0066"] {
            let departure = row(&served, uid);
            assert_eq!(departure["platform"], Value::Null, "{uid}");
            assert_eq!(departure["platformStatus"], "toBeAnnounced", "{uid}");
        }
        assert_eq!(row(&served, "ZB0065")["platform"], "2");
        let announced = row(&served, "ZB0067");
        assert_eq!(announced["platform"], "6");
        assert_eq!(announced["platformStatus"], "confirmed");

        // Off and shadow: the timetable's answer only.
        for mode in [DarwinTurnaround::Off, DarwinTurnaround::Shadow] {
            let router = router(pool.clone(), with(mode));
            let (board, _) = board(&router, "/stations/ZBA/board?limit=30").await;
            let unit = row(&board, "ZB0060");
            assert_eq!(unit["platform"], "12", "{mode:?}");
            assert_eq!(unit["platformBasis"], "booked", "{mode:?}");
            let changed = row(&board, "ZB0061");
            assert_eq!(changed["platform"], "4", "{mode:?}");
            assert_eq!(changed["platformBasis"], "inbound", "{mode:?}");
            assert_eq!(row(&board, "ZB0065")["platformStatus"], "toBeAnnounced");
        }
    }

    /// A loop working from `ZLP` back to `ZLP` (10:30 to 11:30), its calling
    /// pattern in `schedule_calling_points_full` and the stations' names.
    async fn seed_loop(pool: &PgPool) {
        for (crs, name) in [("ZLP", "Zed Loop"), ("ZLB", "Zed Bee"), ("ZLD", "Zed Dee")] {
            sqlx::query("INSERT INTO stations (crs, name) VALUES ($1, $2) ON CONFLICT DO NOTHING")
                .bind(crs)
                .bind(name)
                .execute(pool)
                .await
                .unwrap();
        }
        // (seq, tiploc, crs, kind, arrival, departure, public stop)
        let pattern = [
            (
                0_i16,
                "ZLPT",
                "ZLP",
                "origin",
                None,
                Some("10:30:00"),
                false,
            ),
            (
                1,
                "ZLBT",
                "ZLB",
                "intermediate",
                Some("10:40:00"),
                Some("10:41:00"),
                true,
            ),
            (
                2,
                "ZLCT",
                "ZLC",
                "intermediate",
                Some("11:00:00"),
                Some("11:00:00"),
                false,
            ),
            (
                3,
                "ZLDT",
                "ZLD",
                "intermediate",
                Some("11:05:00"),
                Some("11:06:00"),
                true,
            ),
            (
                4,
                "ZLET",
                "ZLE",
                "intermediate",
                Some("11:20:00"),
                Some("11:21:00"),
                true,
            ),
            (5, "ZLPT", "ZLP", "terminate", Some("11:30:00"), None, false),
        ];
        for (seq, tiploc, crs, kind, arrival, departure, public) in pattern {
            sqlx::query(
                "INSERT INTO tiploc_crs (tiploc, crs, station_name, stanox, source_sequence) \
                 VALUES ($1, $2, 'x', $3, 1) ON CONFLICT DO NOTHING",
            )
            .bind(tiploc)
            .bind(crs)
            .bind(format!("9{seq}{crs}"))
            .execute(pool)
            .await
            .unwrap();
            sqlx::query(
                "INSERT INTO schedule_calling_points_full \
                    (service_date, uid, seq, tiploc, kind, booked_arrival, booked_departure, \
                     day_offset, can_board, can_alight) \
                 VALUES ($1, 'ZL0001', $2, $3, $4, $5, $6, 0, $7, $7)",
            )
            .bind(date(DATE))
            .bind(seq)
            .bind(tiploc)
            .bind(kind)
            .bind(arrival.map(time))
            .bind(departure.map(time))
            .bind(public)
            .execute(pool)
            .await
            .unwrap();
        }
        // The loop's timetable row (it starts and ends at ZLP), and an
        // ordinary train from ZLP to ZBB.
        sqlx::query(
            "INSERT INTO schedule_destination_departures \
                (service_date, destination_crs, scheduled, train_uid, origin_crs, \
                 true_origin_crs, public_departure, operator_atoc, destination_arrival, \
                 public_destination_arrival) \
             VALUES ($1, 'ZLP', '10:30:00', 'ZL0001', 'ZLP', 'ZLP', '10:30:00', 'ZQ', \
                     '11:30:00', '11:30:00'), \
                    ($1, 'ZBB', '10:35:00', 'ZL0002', 'ZLP', 'ZLP', '10:35:00', 'ZQ', \
                     '11:35:00', '11:35:00')",
        )
        .bind(date(DATE))
        .execute(pool)
        .await
        .unwrap();
    }

    #[sqlx::test(migrator = "ds_store::migrate::MIGRATOR")]
    #[ignore = "needs DATABASE_URL (a role that can create databases)"]
    async fn a_loop_working_has_a_via_and_no_other_row_does(pool: PgPool) {
        let _now = crate::routes::pin_london_now_for_tests(ten_oclock());
        seed_loop(&pool).await;
        let router = router(pool, enabled(&[]));

        // Departures: bound for the station itself. The stop nearest the
        // middle (11:00) is the pass at ZLC, which is not public, so ZLD.
        let (departures_board, body) = board(&router, "/stations/ZLP/board").await;
        let looped = row(&departures_board, "ZL0001");
        assert_eq!(looped["destinationCrs"], "ZLP");
        assert_eq!(looped["destinationName"], "Zed Loop");
        assert_eq!(looped["via"], "Zed Dee", "{body}");
        // Every row carries `via`; an ordinary service has none.
        assert!(row(&departures_board, "ZL0002")["via"].is_null(), "{body}");
        assert!(row(&departures_board, "ZL0002").get("via").is_some());

        // Arrivals: origin equals destination.
        let (arrivals_board, body) = board(&router, "/stations/ZLP/board?board=arrivals").await;
        let looped = arrival(&arrivals_board, "ZL0001");
        assert_eq!(looped["originCrs"], "ZLP");
        assert_eq!(looped["destinationCrs"], "ZLP");
        assert_eq!(looped["terminates"], true);
        assert_eq!(looped["via"], "Zed Dee", "{body}");
    }

    /// `platformConfidence` grades only `likely` rows: `strong` when the
    /// inbound and booked platforms agree, `standard` when they disagree or
    /// a booked-only prediction has nothing against it, `weak` for a
    /// booked-only prediction of a listed operator or at a listed station.
    #[sqlx::test(migrator = "ds_store::migrate::MIGRATOR")]
    #[ignore = "needs DATABASE_URL (a role that can create databases)"]
    async fn a_likely_platform_carries_its_confidence(pool: PgPool) {
        let _now = crate::routes::pin_london_now_for_tests(ten_oclock());
        station(&pool).await;
        let hidden = || Darwin {
            platform: Some("9Z"),
            platform_suppressed: true,
            ..Darwin::default()
        };
        // Inbound at 5, booked 5: they agree.
        timetable(&pool, DATE, "ZB0060", "10:30:00", 0, None, Some("5")).await;
        darwin(&pool, DATE, "ZB0060", "10:30", hidden()).await;
        turnaround(&pool, "ZB0060", "ZB0160", "inferred").await;
        inbound(
            &pool,
            "ZB0160",
            Darwin {
                platform: Some("5"),
                ..Darwin::default()
            },
        )
        .await;
        // Inbound at 6, booked 5: the inbound is shown, at standard.
        timetable(&pool, DATE, "ZB0061", "10:35:00", 0, None, Some("5")).await;
        darwin(&pool, DATE, "ZB0061", "10:35", hidden()).await;
        turnaround(&pool, "ZB0061", "ZB0161", "inferred").await;
        inbound(
            &pool,
            "ZB0161",
            Darwin {
                platform: Some("6"),
                ..Darwin::default()
            },
        )
        .await;
        // Booked only, an operator not on the list.
        timetable(&pool, DATE, "ZB0062", "10:40:00", 0, None, Some("3")).await;
        darwin(&pool, DATE, "ZB0062", "10:40", hidden()).await;
        // Booked only, a listed operator.
        timetable(&pool, DATE, "ZB0063", "10:45:00", 0, None, Some("3")).await;
        darwin(&pool, DATE, "ZB0063", "10:45", hidden()).await;
        sqlx::query(
            "UPDATE schedule_destination_departures SET operator_atoc = 'VT' \
             WHERE train_uid = 'ZB0063'",
        )
        .execute(&pool)
        .await
        .unwrap();
        // Announced: no tier.
        timetable(&pool, DATE, "ZB0064", "10:50:00", 0, None, Some("3")).await;
        darwin(
            &pool,
            DATE,
            "ZB0064",
            "10:50",
            Darwin {
                platform: Some("4"),
                confirmed: true,
                ..Darwin::default()
            },
        )
        .await;
        // The timetable's platform, not hidden: `booked`, no tier.
        timetable(&pool, DATE, "ZB0065", "10:55:00", 0, None, Some("2")).await;

        let mut settings = enabled(&[]);
        settings.confidence.weak_operators = std::collections::BTreeSet::from(["VT".to_string()]);
        settings.confidence.weak_crs = std::collections::BTreeSet::new();
        let (first, text) = board(
            &router(pool.clone(), settings.clone()),
            "/stations/ZBA/board?limit=30",
        )
        .await;
        assert!(!text.contains("9Z"), "a hidden platform leaked: {text}");
        let tier = |uid: &str| {
            let departure = row(&first, uid);
            serde_json::json!([
                departure["platform"],
                departure["platformStatus"],
                departure["platformBasis"],
                departure["platformConfidence"],
            ])
        };
        assert_eq!(
            tier("ZB0060"),
            serde_json::json!(["5", "likely", "inbound", "strong"])
        );
        assert_eq!(
            tier("ZB0061"),
            serde_json::json!(["6", "likely", "inbound", "standard"])
        );
        assert_eq!(
            tier("ZB0062"),
            serde_json::json!(["3", "likely", "booked", "standard"])
        );
        assert_eq!(
            tier("ZB0063"),
            serde_json::json!(["3", "likely", "booked", "weak"])
        );
        assert_eq!(
            tier("ZB0064"),
            serde_json::json!(["4", "confirmed", null, null])
        );
        assert_eq!(
            tier("ZB0065"),
            serde_json::json!(["2", "booked", null, null])
        );
        // The field is always there, `null` when not graded.
        assert!(
            row(&first, "ZB0064")
                .as_object()
                .unwrap()
                .contains_key("platformConfidence")
        );

        // A listed station makes every booked-only prediction weak; the
        // inbound tiers do not change.
        settings.confidence.weak_crs = std::collections::BTreeSet::from([CRS.to_string()]);
        let (second, _) = board(&router(pool, settings), "/stations/ZBA/board?limit=30").await;
        let confidence = |uid: &str| row(&second, uid)["platformConfidence"].clone();
        assert_eq!(confidence("ZB0060"), "strong");
        assert_eq!(confidence("ZB0061"), "standard");
        assert_eq!(confidence("ZB0062"), "weak");
        assert_eq!(confidence("ZB0063"), "weak");
    }

    /// Marks the train a bus, ferry or whatever `mode` says.
    async fn service_mode(pool: &PgPool, service_date: &str, uid: &str, mode: &str) {
        sqlx::query(
            "INSERT INTO schedule_services (service_date, uid, mode, stp) VALUES ($1, $2, $3, 'P')",
        )
        .bind(date(service_date))
        .bind(uid)
        .bind(mode)
        .execute(pool)
        .await
        .unwrap();
    }

    /// Every row says what it is, and a bus or ferry has no platform from
    /// any source: the timetable, Darwin, the station's board or the
    /// working before it. Nor does it stand in the way of a train's.
    #[sqlx::test(migrator = "ds_store::migrate::MIGRATOR")]
    #[ignore = "needs DATABASE_URL (a role that can create databases)"]
    async fn a_bus_is_marked_and_never_has_a_trains_platform(pool: PgPool) {
        let _now = crate::routes::pin_london_now_for_tests(ten_oclock());
        station(&pool).await;
        for (uid, booked, headcode, mode) in [
            ("ZM0001", "10:05:00", "1M01", None),
            ("ZM0002", "10:05:00", "1M01", Some("replacement_bus")),
            ("ZM0003", "10:10:00", "0B00", Some("bus")),
            ("ZM0004", "10:15:00", "0S00", Some("ferry")),
            ("ZM0005", "10:20:00", "1M05", Some("train")),
        ] {
            timetable(&pool, DATE, uid, booked, 0, Some(headcode), Some("6")).await;
            if let Some(mode) = mode {
                service_mode(&pool, DATE, uid, mode).await;
            }
        }
        darwin(
            &pool,
            DATE,
            "ZM0003",
            "10:10",
            Darwin {
                platform: Some("2"),
                confirmed: true,
                ..Darwin::default()
            },
        )
        .await;
        for uid in ["ZM0004", "ZM0005"] {
            turnaround(&pool, uid, &format!("{uid}P"), "inferred").await;
            let arrived = Darwin {
                platform: Some("8"),
                ..Darwin::default()
            };
            inbound(&pool, &format!("{uid}P"), arrived).await;
        }
        let departures = serde_json::json!([{
            "service_id": "token", "operator": "ZQ", "destination_crs": "ZBB",
            "scheduled": "10:05", "estimated": "On time", "is_cancelled": false,
            "delay_minutes": 0, "headcode": "1M01", "platform": "6L",
        }]);
        sqlx::query("INSERT INTO station_samples (crs, polled_at, departures) VALUES ($1, $2, $3)")
            .bind(CRS)
            .bind(ten_oclock() - chrono::Duration::minutes(1))
            .bind(&departures)
            .execute(&pool)
            .await
            .unwrap();
        let router = router(pool, enabled(&[]));
        let (board, _) = board(&router, "/stations/ZBA/board?limit=30").await;
        for (uid, mode, live) in [
            // No row: not known to be a train.
            ("ZM0001", None, None),
            ("ZM0002", Some("replacementBus"), Some(false)),
            ("ZM0003", Some("bus"), Some(false)),
            ("ZM0004", Some("ferry"), Some(false)),
            ("ZM0005", Some("train"), Some(true)),
        ] {
            let row = row(&board, uid);
            // Left out, not `null`, when unknown.
            let text = row.get("serviceMode").map(|v| v.as_str().unwrap());
            assert_eq!(text, mode, "{uid}");
            let tracked = row.get("liveTracking").map(|v| v.as_bool().unwrap());
            assert_eq!(tracked, live, "{uid}");
            if live == Some(false) {
                assert_eq!(row["platform"], Value::Null, "{uid}");
                assert_eq!(row["platformStatus"], "none", "{uid}");
                assert_eq!(row["platformBasis"], Value::Null, "{uid}");
                assert_eq!(row["platformConfidence"], Value::Null, "{uid}");
            }
        }
        assert_eq!(row(&board, "ZM0001")["platform"], "6L");
        assert_eq!(row(&board, "ZM0005")["platform"], "8");
    }

    /// With no mode to read, the headcode still tells a bus or ferry. Any
    /// other service is of unknown mode, not a train, and keeps its platform.
    #[sqlx::test(migrator = "ds_store::migrate::MIGRATOR")]
    #[ignore = "needs DATABASE_URL (a role that can create databases)"]
    async fn a_failed_mode_read_falls_back_to_the_headcode(pool: PgPool) {
        let _now = crate::routes::pin_london_now_for_tests(ten_oclock());
        station(&pool).await;
        for (uid, booked, headcode) in [
            ("ZM0021", "10:05:00", "0B00"),
            ("ZM0022", "10:06:00", "0S00"),
            ("ZM0023", "10:07:00", "1M01"),
        ] {
            timetable(&pool, DATE, uid, booked, 0, Some(headcode), Some("6")).await;
        }
        timetable(&pool, DATE, "ZM0024", "10:08:00", 0, None, Some("6")).await;
        sqlx::query("ALTER TABLE schedule_services RENAME TO schedule_services_gone")
            .execute(&pool)
            .await
            .unwrap();
        let router = router(pool, enabled(&[]));
        let (board, _) = board(&router, "/stations/ZBA/board").await;
        for (uid, mode, platform) in [
            ("ZM0021", Some("bus"), Value::Null),
            ("ZM0022", Some("ferry"), Value::Null),
            ("ZM0023", None, "6".into()),
            ("ZM0024", None, "6".into()),
        ] {
            let read = row(&board, uid).get("serviceMode");
            assert_eq!(read.map(|v| v.as_str().unwrap()), mode, "{uid}");
            let tracked = row(&board, uid).get("liveTracking");
            assert_eq!(
                tracked.map(|v| v.as_bool().unwrap()),
                mode.map(|_| false),
                "{uid}"
            );
            assert_eq!(row(&board, uid)["platform"], platform, "{uid}");
        }
    }

    /// A mode this build does not know is unknown, not a train.
    #[sqlx::test(migrator = "ds_store::migrate::MIGRATOR")]
    #[ignore = "needs DATABASE_URL (a role that can create databases)"]
    async fn an_unrecognised_mode_is_unknown(pool: PgPool) {
        let _now = crate::routes::pin_london_now_for_tests(ten_oclock());
        station(&pool).await;
        // The column's CHECK allows only today's words.
        sqlx::query("ALTER TABLE schedule_services DROP CONSTRAINT schedule_services_mode_check")
            .execute(&pool)
            .await
            .unwrap();
        for (uid, booked, mode) in [
            ("ZM0031", "10:05:00", "hovercraft"),
            ("ZM0032", "10:06:00", "train"),
        ] {
            timetable(&pool, DATE, uid, booked, 0, Some("1M01"), Some("6")).await;
            service_mode(&pool, DATE, uid, mode).await;
        }
        let router = router(pool, enabled(&[]));
        let (board, _) = board(&router, "/stations/ZBA/board").await;
        assert!(row(&board, "ZM0031").get("serviceMode").is_none());
        assert!(row(&board, "ZM0031").get("liveTracking").is_none());
        assert_eq!(row(&board, "ZM0031")["platform"], "6");
        assert_eq!(row(&board, "ZM0032")["serviceMode"], "train");
        assert_eq!(row(&board, "ZM0032")["liveTracking"], true);
    }

    /// The arrivals board says so too, by each row's own service date: the
    /// same uid can be a bus one day and a train the next.
    #[sqlx::test(migrator = "ds_store::migrate::MIGRATOR")]
    #[ignore = "needs DATABASE_URL (a role that can create databases)"]
    async fn an_arrivals_mode_is_its_own_dates(pool: PgPool) {
        let _now = crate::routes::pin_london_now_for_tests(
            Utc.with_ymd_and_hms(2099, 11, 5, 0, 20, 0).unwrap(),
        );
        station(&pool).await;
        let late = Arriving {
            day_offset: 1,
            booked_platform: Some("3"),
            ..Arriving::ends("ZM0010", "00:30:00")
        };
        arriving(&pool, DATE, &late).await;
        service_mode(&pool, DATE, "ZM0010", "replacement_bus").await;
        let next = Arriving {
            booked_platform: Some("3"),
            ..Arriving::ends("ZM0010", "00:50:00")
        };
        arriving(&pool, "2099-11-05", &next).await;
        service_mode(&pool, "2099-11-05", "ZM0010", "train").await;
        let router = router(pool, enabled(&[]));
        let (board, _) = board(&router, "/stations/ZBA/board?board=arrivals").await;
        let rows = board["arrivals"].as_array().unwrap();
        assert_eq!(rows.len(), 2, "{board}");
        assert_eq!(rows[0]["serviceMode"], "replacementBus");
        assert_eq!(rows[0]["platform"], Value::Null);
        assert_eq!(rows[1]["serviceMode"], "train");
        assert_eq!(rows[1]["platform"], "3");
    }

    /// The reads use the indexes the module docs name: `EXPLAIN` with
    /// sequential scans disabled, so a predicate that could not use an index
    /// would show a `Seq Scan` on the big tables.
    #[sqlx::test(migrator = "ds_store::migrate::MIGRATOR")]
    #[ignore = "needs DATABASE_URL (a role that can create databases)"]
    async fn the_reads_use_their_indexes(pool: PgPool) {
        async fn plan(pool: &PgPool, sql: &str) -> String {
            let mut tx = pool.begin().await.unwrap();
            sqlx::query("SET LOCAL enable_seqscan = off")
                .execute(&mut *tx)
                .await
                .unwrap();
            let lines: Vec<String> = sqlx::query_scalar(&format!("EXPLAIN {sql}"))
                .fetch_all(&mut *tx)
                .await
                .unwrap_or_else(|err| panic!("EXPLAIN {sql}: {err}"));
            tx.rollback().await.unwrap();
            lines.join("\n")
        }
        let darwin_sql = DARWIN_SQL
            .replace("$1", "ARRAY['ZB0001']")
            .replace("$2", "ARRAY['2099-11-04']")
            .replace("$3", "ARRAY['ZBATIP']");
        let darwin_plan = plan(&pool, &darwin_sql).await;
        assert!(darwin_plan.contains("darwin_calls_pkey"), "{darwin_plan}");
        assert!(
            !darwin_plan.contains("Seq Scan on darwin_calls"),
            "{darwin_plan}"
        );
        assert!(
            !darwin_plan.contains("Seq Scan on darwin_services"),
            "{darwin_plan}"
        );

        let booked_sql = station_board::BOOKED_SQL
            .replace("$1", "ARRAY['ZB0001']")
            .replace("$2", "ARRAY['2099-11-04']")
            .replace("$3", "ARRAY['ZBATIP']");
        let booked_plan = plan(&pool, &booked_sql).await;
        assert!(
            booked_plan.contains("schedule_calling_points_full_pkey"),
            "{booked_plan}"
        );

        let turnaround_sql = station_board::TURNAROUND_SQL
            .replace("$1", "ARRAY['ZB0001']")
            .replace("$2", "ARRAY['2099-11-04']")
            .replace("$3", "ARRAY['ZBATIP']");
        let turnaround_plan = plan(&pool, &turnaround_sql).await;
        assert!(
            turnaround_plan.contains("schedule_turnarounds_pkey"),
            "{turnaround_plan}"
        );

        let loop_sql = station_board::LOOP_CALLS_SQL
            .replace("$1", "ARRAY['ZB0001']")
            .replace("$2", "ARRAY['2099-11-04']");
        let loop_plan = plan(&pool, &loop_sql).await;
        assert!(
            loop_plan.contains("schedule_calling_points_full_pkey"),
            "{loop_plan}"
        );
        assert!(loop_plan.contains("tiploc_crs_pkey"), "{loop_plan}");
        assert!(
            !loop_plan.contains("Seq Scan on schedule_calling_points_full"),
            "{loop_plan}"
        );

        // One station's TIPLOCs, or a platform group's members' together.
        let tiploc_plan = plan(
            &pool,
            &TIPLOCS_SQL.replace("$1", "ARRAY['ZBA', 'ZBB']::text[]"),
        )
        .await;
        assert!(tiploc_plan.contains("tiploc_crs_crs_idx"), "{tiploc_plan}");

        // The late trains: Darwin's calls by station, over the partial
        // indexes the migrations made.
        // Many stations, so an index by station is worth choosing.
        sqlx::query(
            "INSERT INTO darwin_calls (rid, tiploc, wta, wtd, ssd, pta, ptd) \
             SELECT 'R' || i, 'T' || (i % 400), t, t, '2099-11-04', t, \
                    CASE WHEN i % 5 > 0 THEN t END \
             FROM generate_series(1, 20000) AS i, \
                  LATERAL (SELECT to_char(make_time(i % 24, i % 60, 0), 'HH24:MI') AS t) AS x",
        )
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query("ANALYZE darwin_calls")
            .execute(&pool)
            .await
            .unwrap();
        for (sql, indexes) in [
            (
                station_board::LATE_DEPARTURES_SQL,
                &["darwin_calls_tiploc_ssd_ptd"][..],
            ),
            (
                station_board::LATE_ARRIVALS_SQL,
                &[
                    "darwin_calls_tiploc_ssd_ptd",
                    "darwin_calls_tiploc_ssd_pta_terminating",
                ][..],
            ),
        ] {
            let sql = sql
                .replace("$1", "ARRAY['ZBATIP']")
                .replace("$2", "ARRAY['2099-11-04']")
                .replace("$3", "ARRAY['02:00']")
                .replace("$4", "ARRAY['09:45']");
            let late_plan = plan(&pool, &sql).await;
            for index in indexes {
                assert!(late_plan.contains(index), "{index}: {late_plan}");
            }
            assert!(
                !late_plan.contains("Seq Scan on darwin_calls"),
                "{late_plan}"
            );
        }

        // Planner statistics from a table shaped like the real one: many
        // stations and destinations, so an index is worth choosing.
        sqlx::query(
            "INSERT INTO schedule_destination_departures \
                (service_date, destination_crs, scheduled, train_uid, origin_crs, \
                 calling_point_arrival, destination_arrival) \
             SELECT '2099-11-04', 'D' || (i % 60), make_time(i % 24, i % 60, 0), 'U' || i, \
                    'O' || (i % 400), make_time(i % 24, i % 60, 0), make_time(i % 24, i % 60, 0) \
             FROM generate_series(1, 20000) AS i",
        )
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query("ANALYZE schedule_destination_departures")
            .execute(&pool)
            .await
            .unwrap();
        // The arrivals board's timetable reads: the calls over the
        // calling-point index, the termini over the primary key's prefix.
        let literal = |sql: &str| {
            sql.replace("$1", "'2099-11-04'::date")
                .replace("$2", "'ZBA'")
                .replace("$3", "'09:00:00'::time")
                .replace("$4", "true")
        };
        let calls_plan = plan(&pool, &literal(ARRIVAL_CALLS_SQL.as_str())).await;
        assert!(
            calls_plan.contains("schedule_destination_departures_calling_point_idx"),
            "{calls_plan}"
        );
        let termini_plan = plan(&pool, &literal(ARRIVAL_TERMINI_SQL.as_str())).await;
        assert!(
            termini_plan.contains("schedule_destination_departures_pkey"),
            "{termini_plan}"
        );
        let late_plan = plan(
            &pool,
            &LATE_DEPARTURE_ROWS_SQL
                .replace("$1", "'2099-11-04'::date")
                .replace("$2", "ARRAY['U1', 'U2']")
                .replace("$3", "ARRAY['O1']")
                .replace("$4", "NULL::text[]"),
        )
        .await;
        assert!(
            late_plan.contains("schedule_destination_departures_train_uid_service_date"),
            "{late_plan}"
        );
        for plan in [&calls_plan, &termini_plan, &late_plan] {
            assert!(
                !plan.contains("Seq Scan on schedule_destination_departures"),
                "{plan}"
            );
        }
    }

    #[sqlx::test(migrator = "ds_store::migrate::MIGRATOR")]
    #[ignore = "needs DATABASE_URL (a role that can create databases)"]
    async fn a_platform_pseudo_crs_destination_is_named_not_left_as_a_code(pool: PgPool) {
        let _now = crate::routes::pin_london_now_for_tests(ten_oclock());
        seed_board(&pool).await;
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
        sqlx::query(
            "UPDATE schedule_destination_departures SET destination_crs = 'ZRZ' \
             WHERE train_uid = 'ZB0001'",
        )
        .execute(&pool)
        .await
        .unwrap();
        // A code with no name anywhere stays unnamed.
        sqlx::query(
            "UPDATE schedule_destination_departures SET destination_crs = 'ZRQ' \
             WHERE train_uid = 'ZB0002'",
        )
        .execute(&pool)
        .await
        .unwrap();
        let router = router(pool, enabled(&[]));
        let (board, _) = board(&router, "/stations/ZBA/board?limit=30").await;
        let named = row(&board, "ZB0001");
        assert_eq!(named["destinationCrs"], "ZRZ");
        assert_eq!(named["destinationName"], "Zed Reading");
        let unnamed = row(&board, "ZB0002");
        assert_eq!(unnamed["destinationCrs"], "ZRQ");
        assert!(unnamed["destinationName"].is_null(), "{unnamed}");
    }
    /// Holds a platform group set for one test and puts back the one before
    /// it (the groups are shared by the process, as the app shares them).
    struct GroupsGuard(Arc<StationGroups>);

    impl GroupsGuard {
        fn hold(groups: StationGroups) -> Self {
            let before = crs_groups::current();
            crs_groups::replace(groups);
            Self(before)
        }
    }

    impl Drop for GroupsGuard {
        fn drop(&mut self) {
            crs_groups::replace(self.0.as_ref().clone());
        }
    }

    /// `ZGA` is the group's public CRS over `ZGB` (a Crossrail-style
    /// platform set), `ZGC` (an international set with its own station
    /// name) and `ZGD` (a member with no trains).
    fn zed_groups() -> StationGroups {
        StationGroups::from_rows([
            ("ZGA", "ZGA", "public"),
            ("ZGA", "ZGB", "member"),
            ("ZGA", "ZGC", "member"),
            ("ZGA", "ZGD", "member"),
        ])
        .unwrap()
    }

    async fn zed_group_stations(pool: &PgPool) {
        for (tiploc, crs, name) in [
            ("ZGATIP", "ZGA", "ZED GROUP"),
            ("ZGBTIP", "ZGB", "ZED GROUP CROSSRAIL"),
            ("ZGCTIP", "ZGC", "ZED GROUP INTERNATIONAL"),
            ("ZGDTIP", "ZGD", "ZED GROUP HL"),
        ] {
            sqlx::query(
                "INSERT INTO tiploc_crs (tiploc, crs, station_name, stanox, source_sequence) \
                 VALUES ($1, $2, $3, '99902', 1)",
            )
            .bind(tiploc)
            .bind(crs)
            .bind(name)
            .execute(pool)
            .await
            .unwrap();
        }
        sqlx::query("INSERT INTO stations (crs, name) VALUES ('ZGA', 'Zed Group Central')")
            .execute(pool)
            .await
            .unwrap();
        sqlx::query("INSERT INTO stations (crs, name) VALUES ('ZGC', 'Zed Group (Euro)')")
            .execute(pool)
            .await
            .unwrap();
    }

    /// A departure from `crs` (a member of the Zed group) at `tiploc`, to
    /// `ZBB`, with its CIF call (and booked platform).
    async fn group_departure(
        pool: &PgPool,
        uid: &str,
        crs: &str,
        tiploc: &str,
        working: &str,
        booked_platform: Option<&str>,
    ) {
        sqlx::query(
            "INSERT INTO schedule_destination_departures \
                (service_date, destination_crs, scheduled, train_uid, origin_crs, \
                 day_offset, public_departure, operator_atoc, headcode) \
             VALUES ($1, 'ZBB', $2, $3, $4, 0, $2, 'ZQ', '1Z00')",
        )
        .bind(date(DATE))
        .bind(time(working))
        .bind(uid)
        .bind(crs)
        .execute(pool)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO schedule_calling_points_full \
                (service_date, uid, seq, tiploc, kind, booked_departure, day_offset, platform) \
             VALUES ($1, $2, 1, $3, 'origin', $4, 0, $5)",
        )
        .bind(date(DATE))
        .bind(uid)
        .bind(tiploc)
        .bind(time(working))
        .bind(booked_platform)
        .execute(pool)
        .await
        .unwrap();
    }

    /// Darwin's call for `uid` at `tiploc`.
    async fn group_darwin(pool: &PgPool, uid: &str, tiploc: &str, wtd: &str, platform: &str) {
        let rid = format!("{DATE}-{uid}");
        sqlx::query(
            "INSERT INTO darwin_services (rid, uid, ssd, message_ts) VALUES ($1, $2, $3, now())",
        )
        .bind(&rid)
        .bind(uid)
        .bind(date(DATE))
        .execute(pool)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO darwin_calls \
                (rid, tiploc, wtd, ptd, ssd, platform, platform_confirmed, departure_et) \
             VALUES ($1, $2, $3, $3, $4, $5, true, $3)",
        )
        .bind(&rid)
        .bind(tiploc)
        .bind(wtd)
        .bind(date(DATE))
        .bind(platform)
        .execute(pool)
        .await
        .unwrap();
    }

    async fn seed_zed_group(pool: &PgPool) {
        zed_group_stations(pool).await;
        group_departure(pool, "ZG0001", "ZGA", "ZGATIP", "10:05:00", Some("1")).await;
        group_departure(pool, "ZG0002", "ZGB", "ZGBTIP", "10:03:00", Some("9")).await;
        group_darwin(pool, "ZG0002", "ZGBTIP", "10:03", "7").await;
        // A call Darwin does not carry (an international train).
        group_departure(pool, "ZG0003", "ZGC", "ZGCTIP", "10:04:00", Some("A")).await;
        group_departure(pool, "ZG0004", "ZGB", "ZGBTIP", "10:06:00", None).await;
        // One train calling at two members: two calls, each on the board.
        group_departure(pool, "ZG0005", "ZGA", "ZGATIP", "10:10:00", None).await;
        sqlx::query(
            "INSERT INTO schedule_destination_departures \
                (service_date, destination_crs, scheduled, train_uid, origin_crs, \
                 day_offset, public_departure, operator_atoc, headcode) \
             VALUES ($1, 'ZBB', '10:20:00', 'ZG0005', 'ZGB', 0, '10:20:00', 'ZQ', '1Z00')",
        )
        .bind(date(DATE))
        .execute(pool)
        .await
        .unwrap();
        // Another station's train never shows.
        station(pool).await;
        timetable(pool, DATE, "ZB0001", "10:02:00", 0, None, None).await;
    }

    /// A platform group's board has every member's calls, in time order
    /// with no train twice, each labelled by the station it is at.
    #[sqlx::test(migrator = "ds_store::migrate::MIGRATOR")]
    #[ignore = "needs DATABASE_URL (a role that can create databases)"]
    async fn a_group_board_has_its_members_calls_in_order_with_their_labels(pool: PgPool) {
        let _now = crate::routes::pin_london_now_for_tests(ten_oclock());
        let _groups = GroupsGuard::hold(zed_groups());
        seed_zed_group(&pool).await;
        let router = router(pool, enabled(&[]));
        let (group, _) = board(&router, "/stations/ZGA/board?limit=30").await;
        assert_eq!(group["crs"], "ZGA");
        assert_eq!(group["name"], "Zed Group Central");
        assert!(group.get("parentCrs").is_none(), "{group}");
        let rows: Vec<(&str, &str)> = group["departures"]
            .as_array()
            .unwrap()
            .iter()
            .map(|d| {
                (
                    d["uid"].as_str().unwrap(),
                    d["stationCrs"].as_str().unwrap(),
                )
            })
            .collect();
        assert_eq!(
            rows,
            [
                ("ZG0002", "ZGB"),
                ("ZG0003", "ZGC"),
                ("ZG0001", "ZGA"),
                ("ZG0004", "ZGB"),
                ("ZG0005", "ZGA"),
                ("ZG0005", "ZGB"),
            ]
        );
        // The group's own calls carry no label; a member's, its name's.
        assert_eq!(row(&group, "ZG0001")["stationLabel"], Value::Null);
        assert_eq!(row(&group, "ZG0002")["stationLabel"], "Crossrail platforms");
        assert_eq!(row(&group, "ZG0003")["stationLabel"], "Euro");
        // Darwin's platform at the member's TIPLOC, and a call Darwin does
        // not carry is `booked`, never `onTime`, and still shown.
        assert_eq!(row(&group, "ZG0002")["platform"], "7");
        assert_eq!(row(&group, "ZG0002")["platformStatus"], "confirmed");
        let international = row(&group, "ZG0003");
        assert_eq!(international["status"], "booked");
        assert_eq!(international["expected"], Value::Null);
        assert_eq!(international["platform"], "A");
        assert_eq!(international["platformStatus"], "booked");
        assert_eq!(group["hasMore"], false);
        // The limit cuts the merged list, not each member's.
        let (cut, _) = board(&router, "/stations/ZGA/board?limit=3").await;
        assert_eq!(uids(&cut), ["ZG0002", "ZG0003", "ZG0001"]);
        assert_eq!(cut["hasMore"], true);
    }

    /// A member's own board is its own calls alone, and names the group.
    #[sqlx::test(migrator = "ds_store::migrate::MIGRATOR")]
    #[ignore = "needs DATABASE_URL (a role that can create databases)"]
    async fn a_member_board_stays_narrow_and_names_its_parent(pool: PgPool) {
        let _now = crate::routes::pin_london_now_for_tests(ten_oclock());
        let _groups = GroupsGuard::hold(zed_groups());
        seed_zed_group(&pool).await;
        let router = router(pool, enabled(&[]));
        let (member, _) = board(&router, "/stations/zgb/board?limit=30").await;
        assert_eq!(member["crs"], "ZGB");
        assert_eq!(member["parentCrs"], "ZGA");
        assert_eq!(uids(&member), ["ZG0002", "ZG0004", "ZG0005"]);
        for departure in member["departures"].as_array().unwrap() {
            assert_eq!(departure["stationCrs"], "ZGB");
            assert_eq!(departure["stationLabel"], Value::Null);
        }
        // A member with nothing scheduled is a known station: an empty
        // board, not a 404.
        let (quiet, _) = board(&router, "/stations/ZGD/board").await;
        assert_eq!(quiet["departures"], serde_json::json!([]));
        assert_eq!(quiet["parentCrs"], "ZGA");
        // A station in no group has no parent.
        let (plain, _) = board(&router, "/stations/ZBA/board").await;
        assert!(plain.get("parentCrs").is_none(), "{plain}");
        assert_eq!(row(&plain, "ZB0001")["stationCrs"], "ZBA");
        assert_eq!(row(&plain, "ZB0001")["stationLabel"], Value::Null);
    }

    /// The arrivals board of a group has the members' arrivals.
    #[sqlx::test(migrator = "ds_store::migrate::MIGRATOR")]
    #[ignore = "needs DATABASE_URL (a role that can create databases)"]
    async fn a_group_arrivals_board_has_its_members_arrivals(pool: PgPool) {
        let _now = crate::routes::pin_london_now_for_tests(ten_oclock());
        let _groups = GroupsGuard::hold(zed_groups());
        zed_group_stations(&pool).await;
        for (uid, crs, arrival) in [("ZG0011", "ZGA", "10:07:00"), ("ZG0012", "ZGC", "10:05:00")] {
            sqlx::query(
                "INSERT INTO schedule_destination_departures \
                    (service_date, destination_crs, scheduled, train_uid, origin_crs, \
                     day_offset, calling_point_arrival, public_calling_point_arrival, \
                     true_origin_crs, operator_atoc, can_alight) \
                 VALUES ($1, 'ZBB', '10:30:00', $2, $3, 0, $4, $4, 'ZQO', 'ZQ', true)",
            )
            .bind(date(DATE))
            .bind(uid)
            .bind(crs)
            .bind(time(arrival))
            .execute(&pool)
            .await
            .unwrap();
        }
        let router = router(pool, enabled(&[]));
        let (group, _) = board(&router, "/stations/ZGA/board?board=arrivals&limit=30").await;
        let rows: Vec<(&str, &str)> = group["arrivals"]
            .as_array()
            .unwrap()
            .iter()
            .map(|a| {
                (
                    a["uid"].as_str().unwrap(),
                    a["stationCrs"].as_str().unwrap(),
                )
            })
            .collect();
        assert_eq!(rows, [("ZG0012", "ZGC"), ("ZG0011", "ZGA")]);
        assert_eq!(group["arrivals"][0]["stationLabel"], "Euro");
        let (member, _) = board(&router, "/stations/ZGC/board?board=arrivals").await;
        assert_eq!(member["parentCrs"], "ZGA");
        assert_eq!(member["arrivals"].as_array().unwrap().len(), 1);
    }

    /// With no groups loaded (an empty or unreadable table) a board is as
    /// it was before the table: the station's own calls, no parent.
    #[sqlx::test(migrator = "ds_store::migrate::MIGRATOR")]
    #[ignore = "needs DATABASE_URL (a role that can create databases)"]
    async fn with_no_groups_a_board_is_as_it_was(pool: PgPool) {
        let _now = crate::routes::pin_london_now_for_tests(ten_oclock());
        let _groups = GroupsGuard::hold(StationGroups::default());
        seed_zed_group(&pool).await;
        let router = router(pool, enabled(&[]));
        let (group, _) = board(&router, "/stations/ZGA/board?limit=30").await;
        assert_eq!(uids(&group), ["ZG0001", "ZG0005"]);
        assert!(group.get("parentCrs").is_none(), "{group}");
        let (member, _) = board(&router, "/stations/ZGB/board?limit=30").await;
        assert!(member.get("parentCrs").is_none(), "{member}");
        assert_eq!(uids(&member), ["ZG0002", "ZG0004", "ZG0005"]);
    }

    /// The migrations' own table (ds-core's seed) loads, and an emptied
    /// one loads as no groups, which `refresh` holds as such.
    #[sqlx::test(migrator = "ds_store::migrate::MIGRATOR")]
    #[ignore = "needs DATABASE_URL (a role that can create databases)"]
    async fn the_seeded_table_loads_and_an_empty_one_is_no_groups(pool: PgPool) {
        let _groups = GroupsGuard::hold(StationGroups::default());
        crs_groups::refresh(&pool).await;
        let loaded = crs_groups::current();
        assert_eq!(loaded.expand("STP"), ["STP", "SPL", "SPX"]);
        assert_eq!(loaded.expand("SPL"), ["SPL"]);
        sqlx::query("DELETE FROM station_crs_groups")
            .execute(&pool)
            .await
            .unwrap();
        crs_groups::refresh(&pool).await;
        assert!(crs_groups::is_empty(&crs_groups::current()));
        // A failed read keeps what is held.
        crs_groups::replace(zed_groups());
        sqlx::query("DROP TABLE station_crs_groups")
            .execute(&pool)
            .await
            .unwrap();
        crs_groups::refresh(&pool).await;
        assert_eq!(crs_groups::current().expand("ZGA").len(), 4);
    }
    /// The stop filters: a group's code covers every member's TIPLOCs, a
    /// member's only its own, and with no groups every code is its own.
    #[sqlx::test(migrator = "ds_store::migrate::MIGRATOR")]
    #[ignore = "needs DATABASE_URL (a role that can create databases)"]
    async fn a_group_code_covers_every_members_tiplocs_in_the_stop_filters(pool: PgPool) {
        use crate::data::stop_filters::{tiplocs_for_codes, tiplocs_for_codes_in};
        zed_group_stations(&pool).await;
        let codes: Vec<String> = ["ZGA", "ZGB", "ZZZ"].map(String::from).to_vec();
        let set = |tiplocs: &[&str]| -> std::collections::HashSet<String> {
            tiplocs.iter().map(|t| (*t).to_string()).collect()
        };
        let grouped = tiplocs_for_codes_in(&pool, &zed_groups(), &codes)
            .await
            .unwrap();
        assert_eq!(
            grouped["ZGA"],
            set(&["ZGATIP", "ZGBTIP", "ZGCTIP", "ZGDTIP"])
        );
        assert_eq!(grouped["ZGB"], set(&["ZGBTIP"]));
        assert!(!grouped.contains_key("ZZZ"));
        let alone = tiplocs_for_codes(&pool, &codes).await.unwrap();
        assert_eq!(alone["ZGA"], set(&["ZGATIP"]));
        assert_eq!(alone["ZGB"], set(&["ZGBTIP"]));
    }
}
