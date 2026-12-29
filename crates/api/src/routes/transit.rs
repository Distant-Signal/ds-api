//! `/public/transit/...`: transit networks that are neither National Rail
//! nor `TfL`, Manchester Metrolink first (docs/superpowers/specs/2026-10-09-
//! transit-networks-design.md §11). Read-only and unauthenticated, from the
//! network's active timetable version (`ds_store::transit::read`).
//!
//! **Dark by default.** A network is served only while it is listed in
//! `API_TRANSIT_NETWORKS` (chart `api.transitNetworks`, empty by default);
//! otherwise every route for it answers 404, and `/transit/networks` is an
//! empty list, which the frontend reads to hide its pages.
//!
//! **Scheduled, never live.** A board carries `"realtime": false` and
//! `"kind": "scheduled"`, and its rows have no expected time, delay,
//! cancellation or status field (spec §2, C6): a timetable says nothing
//! about what ran.
//!
//! **Disruptions** (phase 2, spec §10, §11): a network's lines and a line
//! carry `status`, a line its `situations`, a stop its `notices`, and
//! `/transit/{network}/situations` lists the current and upcoming ones; all
//! from the published situations (`ds_store::transit::disruptions`), shown
//! only while they are under 30 minutes old ("unavailable" after, `none`
//! while the network has none).
//!
//! Path segments: `{network}` and `{line}` are local ids (`metrolink`,
//! `blue`), `{stop}` a station's ATCO code (`9400ZZMAPIC`). Bodies carry the
//! public line id (`metrolink:blue`).

use axum::Json;
use axum::extract::{Path, Query, State};
use axum::http::{StatusCode, header};
use std::collections::BTreeSet;

use chrono::{DateTime, FixedOffset, NaiveDate, Timelike, Utc};
use common::transit::{is_id, is_stop_id};
use ds_store::transit::{disruptions, read};
use serde::{Deserialize, Serialize};

use crate::app::{App, Router};

/// `/transit/networks`.
const NETWORKS_CACHE: &str = "public, max-age=300";
/// A network (its lines and their status), a line, a stop (its notices),
/// the situations, a board.
const SHORT_CACHE: &str = "public, max-age=60";
/// A timetable.
const MEDIUM_CACHE: &str = "public, max-age=300";
/// The stop list.
const LONG_CACHE: &str = "public, max-age=3600";

/// A board's default and largest page.
const DEFAULT_LIMIT: i64 = 20;
const MAX_LIMIT: i64 = 100;
/// The line timetable's default window.
const DEFAULT_WINDOW_S: i32 = 3 * 3600;
/// Until this time the service day is the day before: the trams and trains
/// running then are the last of its evening (its `24:xx`). 04:00, but 03:00
/// for `TfL`, whose timetable lists what starts after that under the new day.
const NIGHT_ENDS_S: i32 = 4 * 3600;
const TFL_NIGHT_ENDS_S: i32 = 3 * 3600;

type Reply<T> = Result<([(header::HeaderName, &'static str); 1], Json<T>), (StatusCode, String)>;

pub fn router() -> Router {
    Router::new()
        .route("/transit/networks", axum::routing::get(list_networks))
        .route("/transit/rail-links", axum::routing::get(rail_links))
        .route("/transit/{network}", axum::routing::get(get_network))
        .route(
            "/transit/{network}/lines/{line}",
            axum::routing::get(get_line),
        )
        .route(
            "/transit/{network}/lines/{line}/timetable",
            axum::routing::get(get_line_timetable),
        )
        .route(
            "/transit/{network}/situations",
            axum::routing::get(get_situations),
        )
        .route(
            "/transit/{network}/situations/{situation}",
            axum::routing::get(get_situation),
        )
        .route("/transit/{network}/stops", axum::routing::get(list_stops))
        .route(
            "/transit/{network}/stops/{stop}",
            axum::routing::get(get_stop),
        )
        .route(
            "/transit/{network}/stops/{stop}/departures",
            axum::routing::get(get_departures),
        )
}

/// The networks this api serves (`API_TRANSIT_NETWORKS`, empties dropped).
fn enabled(app: &App) -> Vec<String> {
    app.config
        .transit_networks
        .iter()
        .map(|n| n.trim().to_owned())
        .filter(|n| !n.is_empty())
        .collect()
}

fn not_found(what: &str) -> (StatusCode, String) {
    (StatusCode::NOT_FOUND, format!("no such {what}"))
}

/// 404 unless `network` is served.
fn check_network(app: &App, network: &str) -> Result<(), (StatusCode, String)> {
    if is_id(network) && enabled(app).iter().any(|n| n == network) {
        Ok(())
    } else {
        Err(not_found("transit network"))
    }
}

#[expect(
    clippy::needless_pass_by_value,
    reason = "used as a map_err callback, which passes the error by value"
)]
fn internal_error(err: anyhow::Error) -> (StatusCode, String) {
    if let Some(unavailable) = crate::unavailable::response_for(&err) {
        return unavailable;
    }
    tracing::error!(error = ?err, "transit query failed");
    (
        StatusCode::INTERNAL_SERVER_ERROR,
        "query failed".to_string(),
    )
}

#[expect(
    clippy::unnecessary_wraps,
    reason = "every handler returns it as its Reply"
)]
fn reply<T>(cache: &'static str, body: T) -> Reply<T> {
    Ok(([(header::CACHE_CONTROL, cache)], Json(body)))
}

async fn list_networks(State(app): State<App>) -> Reply<TransitNetworksResponse> {
    let networks = read::list_networks(&app.database, &enabled(&app))
        .await
        .map_err(internal_error)?;
    // `tripPlanning` (DS-164): whether `/Trips/plan` plans with the network
    // (`API_TRIP_PLAN_TRANSIT_NETWORKS`), so the planner offers its stops.
    // Absent while that list is empty, so the body is as before.
    let planner = crate::data::transit_planning::enabled_networks();
    reply(NETWORKS_CACHE, networks_response(networks, &planner))
}

/// `GET /public/transit/networks`'s body.
#[derive(Debug, Serialize, ts_rs::TS)]
pub(crate) struct TransitNetworksResponse {
    networks: Vec<TransitNetworkEntry>,
}

/// One network of [`TransitNetworksResponse`].
#[derive(Debug, Serialize, ts_rs::TS)]
#[serde(rename_all = "camelCase")]
#[ts(rename = "TransitNetwork")]
pub(crate) struct TransitNetworkEntry {
    #[serde(flatten)]
    network: read::NetworkSummary,
    /// Whether `/Trips/plan` plans with the network; absent while no
    /// network is planned with.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    trip_planning: Option<bool>,
}

fn networks_response(
    networks: Vec<read::NetworkSummary>,
    planner: &[String],
) -> TransitNetworksResponse {
    TransitNetworksResponse {
        networks: networks
            .into_iter()
            .map(|network| TransitNetworkEntry {
                trip_planning: (!planner.is_empty()).then(|| planner.contains(&network.id)),
                network,
            })
            .collect(),
    }
}

#[derive(Debug, Deserialize)]
struct RailLinksQuery {
    crs: Option<String>,
}

/// `/transit/rail-links?crs=MAN`: the transit stops of every served network
/// linked to that National Rail station (spec §12.1), for its station
/// page. Empty while no network is served, or for a CRS with no link.
async fn rail_links(
    State(app): State<App>,
    Query(query): Query<RailLinksQuery>,
) -> Reply<TransitRailLinksResponse> {
    let crs = query.crs.unwrap_or_default().to_ascii_uppercase();
    if crs.len() != 3 || !crs.bytes().all(|b| b.is_ascii_uppercase()) {
        return Err(bad_request("crs must be three letters"));
    }
    let networks = enabled(&app);
    let links = if networks.is_empty() {
        Vec::new()
    } else {
        read::rail_links_for_crs(&app.database, &networks, &crs)
            .await
            .map_err(internal_error)?
    };
    reply(LONG_CACHE, TransitRailLinksResponse { links })
}

/// `GET /public/transit/rail-links`'s body: the transit stops linked to a
/// station.
#[derive(Debug, Serialize, ts_rs::TS)]
pub(crate) struct TransitRailLinksResponse {
    links: Vec<read::StationTransitLink>,
}

/// A network's status feed: its `state` and when it was last read.
#[derive(Debug, Serialize, ts_rs::TS)]
#[serde(rename_all = "camelCase")]
pub(crate) struct TransitStatusAsOf {
    state: disruptions::StatusState,
    as_of: Option<DateTime<Utc>>,
}

/// A National Rail catalogue line a `TfL` network page links to.
#[derive(Debug, Serialize, ts_rs::TS)]
#[ts(rename = "TransitNationalRailLine")]
pub(crate) struct NationalRailLineRef {
    id: String,
    name: String,
}

/// `GET /public/transit/{network}`'s body.
#[derive(Debug, Serialize, ts_rs::TS)]
#[serde(rename_all = "camelCase")]
#[ts(rename = "TransitNetworkDetail")]
pub(crate) struct TransitNetworkDetailResponse {
    #[serde(flatten)]
    network: read::NetworkSummary,
    /// The `TfL` network's lines that are National Rail catalogue lines
    /// here (the `TfL` design §8.2); absent on other networks.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    national_rail_lines: Option<Vec<NationalRailLineRef>>,
    lines: Vec<TransitNetworkLine>,
    status: TransitStatusAsOf,
    #[ts(as = "crate::ts_values::TransitStatusSource")]
    status_source: &'static str,
}

/// A line of [`TransitNetworkDetailResponse`], with its status.
#[derive(Debug, Serialize, ts_rs::TS)]
pub(crate) struct TransitNetworkLine {
    #[serde(flatten)]
    line: read::LineSummary,
    status: disruptions::LineStatusView,
}

/// `GET /public/transit/{network}/lines/{line}`'s body.
#[derive(Debug, Serialize, ts_rs::TS)]
#[serde(rename_all = "camelCase")]
#[ts(rename = "TransitLineDetail")]
pub(crate) struct TransitLineDetailResponse {
    #[serde(flatten)]
    line: read::LineDetail,
    status: disruptions::LineStatusView,
    situations: disruptions::SituationsView,
    frequency: Option<read::LineFrequency>,
    #[ts(as = "crate::ts_values::TransitStatusSource")]
    status_source: &'static str,
}

/// `GET /public/transit/{network}/situations/{situation}`'s body.
#[derive(Debug, Serialize, ts_rs::TS)]
#[ts(rename = "TransitSituationDetail")]
pub(crate) struct TransitSituationDetailResponse {
    #[serde(flatten)]
    situation: disruptions::SituationDetailView,
    status: TransitStatusAsOf,
}

/// A scheduled answer's markers: no live data (`realtime: false`) and
/// `kind: "scheduled"`.
#[derive(Debug, Clone, Copy, Serialize, ts_rs::TS)]
pub(crate) struct ScheduledOnly {
    #[ts(type = "false")]
    realtime: bool,
    #[ts(type = "\"scheduled\"")]
    kind: &'static str,
}

const SCHEDULED_ONLY: ScheduledOnly = ScheduledOnly {
    realtime: false,
    kind: "scheduled",
};

/// `GET /public/transit/{network}/lines/{line}/timetable`'s body.
#[derive(Debug, Serialize, ts_rs::TS)]
#[ts(rename = "TransitLineTimetable")]
pub(crate) struct TransitLineTimetableResponse {
    #[serde(flatten)]
    timetable: read::LineTimetable,
    #[serde(flatten)]
    scheduled: ScheduledOnly,
}

/// `GET /public/transit/{network}/stops`'s body.
#[derive(Debug, Serialize, ts_rs::TS)]
pub(crate) struct TransitStopsResponse {
    stops: Vec<read::StopSummary>,
}

/// `GET /public/transit/{network}/stops/{stop}`'s body.
#[derive(Debug, Serialize, ts_rs::TS)]
#[serde(rename_all = "camelCase")]
#[ts(rename = "TransitStopDetail")]
pub(crate) struct TransitStopDetailResponse {
    #[serde(flatten)]
    stop: read::StopDetail,
    /// The current situations naming this stop.
    notices: Vec<disruptions::SituationView>,
    first_last: Vec<read::StopFirstLast>,
}

/// `GET /public/transit/{network}/stops/{stop}/departures`'s body.
#[derive(Debug, Serialize, ts_rs::TS)]
#[ts(rename = "TransitBoard")]
pub(crate) struct TransitBoardResponse {
    #[serde(flatten)]
    board: read::Board,
    #[serde(flatten)]
    scheduled: ScheduledOnly,
}

/// Where `network`'s line status comes from: `tfl` (`TfL`'s own line
/// status, the `TfL` design §7: no situations, so pages link to the line's
/// `/lines/tfl-<line>` page for the detail) or `situations` (SIRI-SX).
fn status_source(network: &str) -> &'static str {
    if common::transit::status_from_tfl(network) {
        "tfl"
    } else {
        "situations"
    }
}

/// The situations' state for `network` now (spec §10.2's staleness rule).
async fn status_state(
    app: &App,
    network: &str,
) -> Result<(disruptions::StatusState, Option<DateTime<Utc>>), (StatusCode, String)> {
    let as_of = disruptions::situations_as_of(&app.database, network)
        .await
        .map_err(internal_error)?;
    Ok((disruptions::state_at(as_of, Utc::now()), as_of))
}

/// Each line carries `status` (`disruptions::LineStatusView`): its
/// statuses while the situations are fresh, "unavailable" with the as-of
/// time once they are over 30 minutes old, `none` while the network has
/// no situations at all.
async fn get_network(
    State(app): State<App>,
    Path(network): Path<String>,
) -> Reply<TransitNetworkDetailResponse> {
    check_network(&app, &network)?;
    let Some(summary) = read::get_network(&app.database, &network)
        .await
        .map_err(internal_error)?
    else {
        return Err(not_found("transit network"));
    };
    let lines = read::list_lines(&app.database, &network)
        .await
        .map_err(internal_error)?;
    let (state, as_of) = status_state(&app, &network).await?;
    let stored = disruptions::stored_line_statuses(&app.database, &network)
        .await
        .map_err(internal_error)?;
    reply(
        SHORT_CACHE,
        network_detail(
            summary,
            &app.config.lines,
            lines,
            &stored,
            TransitStatusAsOf { state, as_of },
            &network,
        ),
    )
}

/// [`TransitNetworkDetailResponse`] from what `get_network` reads.
fn network_detail(
    summary: read::NetworkSummary,
    catalogue: &[common::LineDefinition],
    lines: Vec<read::LineSummary>,
    stored: &std::collections::HashMap<
        String,
        (Vec<common::LineStatus>, Vec<common::UpcomingDisruption>),
    >,
    status: TransitStatusAsOf,
    network: &str,
) -> TransitNetworkDetailResponse {
    // The TfL network (the TfL design §8.2): TfL's lines that are National
    // Rail catalogue lines here (the Overground and the Elizabeth line),
    // which its page links to rather than timetabling again.
    let national_rail_lines = common::transit::status_from_tfl(network).then(|| {
        common::TFL_TO_NR_LINE_ID
            .iter()
            .filter_map(|(_, nr)| catalogue.iter().find(|line| line.id == *nr))
            .map(|line| NationalRailLineRef {
                id: line.id.clone(),
                name: line.name.clone(),
            })
            .collect()
    });
    let lines = lines
        .into_iter()
        .map(|line| TransitNetworkLine {
            status: disruptions::line_view(status.state, status.as_of, stored.get(&line.line_id)),
            line,
        })
        .collect();
    TransitNetworkDetailResponse {
        network: summary,
        national_rail_lines,
        lines,
        status,
        status_source: status_source(network),
    }
}

#[derive(Debug, Deserialize)]
struct LineQuery {
    /// The frequency summary's date (default: today in London).
    date: Option<NaiveDate>,
}

/// The line, its `status`, the current and upcoming `situations` that
/// concern it (those changing its status, and stop notices for its
/// stations), and its `frequency` on `?date=` (the `TfL` design §8.3).
async fn get_line(
    State(app): State<App>,
    Path((network, line)): Path<(String, String)>,
    Query(query): Query<LineQuery>,
) -> Reply<TransitLineDetailResponse> {
    check_network(&app, &network)?;
    if !is_id(&line) {
        return Err(not_found("line"));
    }
    let Some(detail) = read::get_line(&app.database, &network, &line)
        .await
        .map_err(internal_error)?
    else {
        return Err(not_found("line"));
    };
    let (state, as_of) = status_state(&app, &network).await?;
    let stored = disruptions::stored_line_statuses(&app.database, &network)
        .await
        .map_err(internal_error)?;
    let situations = disruptions::stored_situations(&app.database, &network)
        .await
        .map_err(internal_error)?;
    let stations: BTreeSet<String> = detail
        .directions
        .iter()
        .flat_map(|d| d.stations.iter().map(|s| s.id.clone()))
        .collect();
    let view = disruptions::situations_view(&network, &situations, state, as_of, Utc::now(), |s| {
        disruptions::concerns(s, &line, &stations)
    });
    let date = query
        .date
        .unwrap_or_else(|| super::london_now().date_naive());
    let frequency = read::line_frequency(&app.database, &network, &line, date)
        .await
        .map_err(internal_error)?;
    reply(
        SHORT_CACHE,
        TransitLineDetailResponse {
            status: disruptions::line_view(state, as_of, stored.get(&line)),
            line: detail,
            situations: view,
            frequency,
            status_source: status_source(&network),
        },
    )
}

/// `/transit/{network}/situations`: every current and upcoming situation.
async fn get_situations(
    State(app): State<App>,
    Path(network): Path<String>,
) -> Reply<disruptions::SituationsView> {
    check_network(&app, &network)?;
    if read::get_network(&app.database, &network)
        .await
        .map_err(internal_error)?
        .is_none()
    {
        return Err(not_found("transit network"));
    }
    let (state, as_of) = status_state(&app, &network).await?;
    let situations = disruptions::stored_situations(&app.database, &network)
        .await
        .map_err(internal_error)?;
    let view =
        disruptions::situations_view(&network, &situations, state, as_of, Utc::now(), |_| true);
    reply(SHORT_CACHE, view)
}

/// A situation id as the feed gives it: 1 to 128 characters (the
/// table's CHECK), none of them a control character.
fn is_situation_id(id: &str) -> bool {
    (1..=128).contains(&id.chars().count()) && !id.chars().any(char::is_control)
}

/// `/transit/{network}/situations/{situation}`: one situation for its own
/// page (`/transit/<network>/incidents/<id>`), listed or ended (kept a week
/// after it ends): where it stands, the lines it changes and how, and its
/// times, with the network's `status` (its situations' freshness), so a
/// page can say when what it shows was last read.
async fn get_situation(
    State(app): State<App>,
    Path((network, situation)): Path<(String, String)>,
) -> Reply<TransitSituationDetailResponse> {
    check_network(&app, &network)?;
    if !is_situation_id(&situation) {
        return Err(not_found("disruption"));
    }
    let Some(stored) = disruptions::stored_situation(&app.database, &network, &situation)
        .await
        .map_err(internal_error)?
    else {
        return Err(not_found("disruption"));
    };
    let lines = disruptions::network_lines(&app.database, &network)
        .await
        .map_err(internal_error)?;
    let (state, as_of) = status_state(&app, &network).await?;
    reply(
        SHORT_CACHE,
        TransitSituationDetailResponse {
            situation: disruptions::detail_view(&network, &stored, &lines, Utc::now()),
            status: TransitStatusAsOf { state, as_of },
        },
    )
}

#[derive(Debug, Deserialize)]
struct TimetableQuery {
    date: Option<NaiveDate>,
    direction: Option<String>,
    /// `HH:MM`.
    from: Option<String>,
    to: Option<String>,
    /// A branch of the line (`branches[].id`, the `TfL` design §8.3).
    branch: Option<String>,
}

/// `HH:MM` (to 47:59, a timetable's day) as seconds after midnight.
fn parse_hhmm(text: &str) -> Option<i32> {
    let (h, m) = text.split_once(':')?;
    if !(1..=2).contains(&h.len()) || m.len() != 2 {
        return None;
    }
    let (h, m): (i32, i32) = (h.parse().ok()?, m.parse().ok()?);
    ((0..48).contains(&h) && (0..60).contains(&m)).then_some(h * 3600 + m * 60)
}

fn bad_request(what: &str) -> (StatusCode, String) {
    (StatusCode::BAD_REQUEST, what.to_owned())
}

/// The service day and the start of the line timetable's window when the
/// request names neither: an hour ago, on the hour, on the evening before's
/// timetable until the network's night ends.
fn default_timetable_start(network: &str, now: DateTime<FixedOffset>) -> (NaiveDate, i32) {
    let night_ends_s = if network == "tfl" {
        TFL_NIGHT_ENDS_S
    } else {
        NIGHT_ENDS_S
    };
    let now_s = i32::try_from(now.num_seconds_from_midnight()).unwrap_or(0);
    let today = now.date_naive();
    match today.pred_opt() {
        Some(yesterday) if now_s < night_ends_s => {
            (yesterday, (now_s + 24 * 3600 - 3600) / 3600 * 3600)
        }
        _ => (today, (now_s - 3600).max(0) / 3600 * 3600),
    }
}

async fn get_line_timetable(
    State(app): State<App>,
    Path((network, line)): Path<(String, String)>,
    Query(query): Query<TimetableQuery>,
) -> Reply<TransitLineTimetableResponse> {
    check_network(&app, &network)?;
    if !is_id(&line) {
        return Err(not_found("line"));
    }
    let now = super::london_now();
    let (now_date, now_from_s) = default_timetable_start(&network, now);
    let date = query.date.unwrap_or(now_date);
    let direction = query.direction.unwrap_or_else(|| "outbound".to_owned());
    if !["outbound", "inbound"].contains(&direction.as_str()) {
        return Err(bad_request("direction must be outbound or inbound"));
    }
    let now_s = i32::try_from(now.num_seconds_from_midnight()).unwrap_or(0);
    let from_s = match query.from.as_deref() {
        Some(text) => parse_hhmm(text).ok_or_else(|| bad_request("from must be HH:MM"))?,
        None if query.date.is_none() => now_from_s,
        // A day asked for: an hour ago, on the hour, by the clock.
        None => (now_s - 3600).max(0) / 3600 * 3600,
    };
    let to_s = match query.to.as_deref() {
        Some(text) => parse_hhmm(text).ok_or_else(|| bad_request("to must be HH:MM"))?,
        None => from_s + DEFAULT_WINDOW_S,
    };
    if to_s <= from_s || to_s - from_s > 24 * 3600 {
        return Err(bad_request("to must be after from, within a day"));
    }
    let Some(grid) = read::line_timetable(
        &app.database,
        &network,
        &line,
        read::TimetableWindow {
            date,
            direction: &direction,
            from_s,
            to_s,
            branch: query.branch.as_deref(),
        },
    )
    .await
    .map_err(internal_error)?
    else {
        return Err(not_found("line"));
    };
    reply(
        MEDIUM_CACHE,
        TransitLineTimetableResponse {
            timetable: grid,
            scheduled: SCHEDULED_ONLY,
        },
    )
}

async fn list_stops(
    State(app): State<App>,
    Path(network): Path<String>,
) -> Reply<TransitStopsResponse> {
    check_network(&app, &network)?;
    let stops = read::list_stops(&app.database, &network)
        .await
        .map_err(internal_error)?;
    reply(LONG_CACHE, TransitStopsResponse { stops })
}

/// A stop id as the network's tables spell it. The `tfl` network's
/// stations are `TfL`'s stops, whose pages and ids are the stop areas
/// (`940GZZLUKSX`); the tables hold the access nodes (`9400ZZLUKSX`). Both
/// spellings are taken (the `TfL` design §8.4).
fn table_stop_id(network: &str, stop: &str) -> String {
    match stop.strip_prefix("940G") {
        Some(rest) if common::transit::status_from_tfl(network) => format!("9400{rest}"),
        _ => stop.to_owned(),
    }
}

#[derive(Debug, Deserialize)]
struct StopQuery {
    /// The `firstLast` date (default: today in London).
    date: Option<NaiveDate>,
}

/// A station, its platforms, lines and rail links, its `notices`, and
/// `firstLast`: its first and last departures on `?date=` per line and
/// direction.
async fn get_stop(
    State(app): State<App>,
    Path((network, stop)): Path<(String, String)>,
    Query(query): Query<StopQuery>,
) -> Reply<TransitStopDetailResponse> {
    check_network(&app, &network)?;
    if !is_stop_id(&stop) {
        return Err(not_found("stop"));
    }
    let stop = table_stop_id(&network, &stop);
    let Some(detail) = read::get_stop(&app.database, &network, &stop)
        .await
        .map_err(internal_error)?
    else {
        return Err(not_found("stop"));
    };
    // `notices`: the current situations naming this station (a lift out
    // of service, a stop closed), while the situations are fresh.
    let (state, as_of) = status_state(&app, &network).await?;
    let situations = disruptions::stored_situations(&app.database, &network)
        .await
        .map_err(internal_error)?;
    let view = disruptions::situations_view(&network, &situations, state, as_of, Utc::now(), |s| {
        s.stop_ids.iter().any(|id| id == &stop)
    });
    let date = query
        .date
        .unwrap_or_else(|| super::london_now().date_naive());
    let first_last = read::stop_first_last(&app.database, &network, &stop, date)
        .await
        .map_err(internal_error)?
        .unwrap_or_default();
    reply(
        SHORT_CACHE,
        TransitStopDetailResponse {
            stop: detail,
            notices: view.current,
            first_last,
        },
    )
}

#[derive(Debug, Deserialize)]
struct DeparturesQuery {
    date: Option<NaiveDate>,
    /// `HH:MM`; default now (today) or midnight (another date).
    after: Option<String>,
    limit: Option<i64>,
    cursor: Option<String>,
}

async fn get_departures(
    State(app): State<App>,
    Path((network, stop)): Path<(String, String)>,
    Query(query): Query<DeparturesQuery>,
) -> Reply<TransitBoardResponse> {
    check_network(&app, &network)?;
    if !is_stop_id(&stop) {
        return Err(not_found("stop"));
    }
    let stop = table_stop_id(&network, &stop);
    let now = super::london_now();
    let today = now.date_naive();
    let date = query.date.unwrap_or(today);
    let after_s = match query.after.as_deref() {
        Some(text) => parse_hhmm(text)
            .filter(|s| *s < 24 * 3600)
            .ok_or_else(|| bad_request("after must be HH:MM"))?,
        None if date == today => {
            i32::try_from(now.num_seconds_from_midnight()).unwrap_or(0) / 60 * 60
        }
        None => 0,
    };
    let limit = query.limit.unwrap_or(DEFAULT_LIMIT).clamp(1, MAX_LIMIT);
    if query.cursor.as_deref().is_some_and(|c| c.len() > 256) {
        return Err(bad_request("cursor too long"));
    }
    let Some(board) = read::stop_departures(
        &app.database,
        &network,
        &stop,
        date,
        after_s,
        query.cursor.as_deref(),
        limit,
    )
    .await
    .map_err(internal_error)?
    else {
        return Err(not_found("stop"));
    };
    reply(
        SHORT_CACHE,
        TransitBoardResponse {
            board,
            scheduled: SCHEDULED_ONLY,
        },
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{Value, json};

    fn at(text: &str) -> DateTime<Utc> {
        text.parse().unwrap()
    }

    fn v<T: Serialize>(body: &T) -> Value {
        serde_json::to_value(body).unwrap()
    }

    /// `base` with `extra`'s keys set, as the handlers built their bodies
    /// before they were typed (`to_json` then `body[key] = ...`).
    fn legacy<T: Serialize>(base: &T, extra: &[(&str, Value)]) -> Value {
        let mut body = v(base);
        for (key, value) in extra {
            body[*key] = value.clone();
        }
        body
    }

    fn network() -> read::NetworkSummary {
        read::NetworkSummary {
            id: "metrolink".to_string(),
            name: "Metrolink".to_string(),
            mode: "tram".to_string(),
            attribution: json!({ "licence": "OGL-UK-3.0", "text": "TfGM" }),
            feed_version: "v1".to_string(),
            horizon_from: Some("2026-11-01".parse().unwrap()),
            horizon_to: None,
            timetable_as_of: Some(at("2026-11-01T03:00:00Z")),
            situations_as_of: None,
        }
    }

    fn line() -> read::LineSummary {
        read::LineSummary {
            id: "metrolink:blue".to_string(),
            line_id: "blue".to_string(),
            name: "Blue".to_string(),
            colour: Some("0072BC".to_string()),
            mode: "tram".to_string(),
            status_line_id: "blue".to_string(),
        }
    }

    fn station() -> read::StationRef {
        read::StationRef {
            id: "9400ZZMAPIC".to_string(),
            name: "Piccadilly".to_string(),
        }
    }

    fn situation() -> disruptions::SituationView {
        disruptions::SituationView {
            id: "s1".to_string(),
            summary: "Lift out of service".to_string(),
            description: None,
            info_url: Some("https://example.invalid".to_string()),
            planned: false,
            reason: None,
            scope: common::transit::SituationScope::Stop,
            lines: vec!["blue".to_string()],
            stops: vec!["9400ZZMAPIC".to_string()],
            advice: vec![],
            validity: vec![common::transit::Period {
                start: at("2026-11-01T06:00:00Z"),
                end: None,
            }],
            starts: None,
        }
    }

    fn status() -> disruptions::LineStatusView {
        disruptions::line_view(
            disruptions::StatusState::Current,
            Some(at("2026-11-01T08:00:00Z")),
            None,
        )
    }

    /// Every transit body serves what its `json!`-patched version did.
    #[test]
    #[expect(
        clippy::too_many_lines,
        reason = "one fixture and one comparison per route"
    )]
    fn typed_transit_bodies_match_the_patched_bodies() {
        let state = disruptions::StatusState::Current;
        let as_of = Some(at("2026-11-01T08:00:00Z"));
        let status_json = json!({ "state": state, "asOf": as_of });

        // The networks, with and without trip planning.
        for planner in [vec![], vec!["metrolink".to_string(), "other".to_string()]] {
            let mut entries = vec![network()];
            entries.push(read::NetworkSummary {
                id: "other".to_string(),
                ..network()
            });
            let expected: Vec<Value> = entries
                .iter()
                .map(|n| {
                    if planner.is_empty() {
                        v(n)
                    } else {
                        legacy(n, &[("tripPlanning", Value::Bool(planner.contains(&n.id)))])
                    }
                })
                .collect();
            assert_eq!(
                v(&networks_response(entries, &planner)),
                json!({ "networks": expected })
            );
        }

        // A network, `TfL`'s (with its National Rail lines) and another.
        for id in ["tfl", "metrolink"] {
            let summary = read::NetworkSummary {
                id: id.to_string(),
                ..network()
            };
            let stored = std::collections::HashMap::new();
            let body = network_detail(
                summary.clone(),
                &[],
                vec![line()],
                &stored,
                TransitStatusAsOf { state, as_of },
                id,
            );
            let mut extra = vec![
                (
                    "lines",
                    json!([legacy(
                        &line(),
                        &[("status", v(&disruptions::line_view(state, as_of, None)))]
                    )]),
                ),
                ("status", status_json.clone()),
                ("statusSource", json!(status_source(id))),
            ];
            if common::transit::status_from_tfl(id) {
                extra.push(("nationalRailLines", json!([])));
            }
            assert_eq!(v(&body), legacy(&summary, &extra));
        }

        // A line, with a frequency and without.
        let detail = || read::LineDetail {
            line: line(),
            directions: vec![read::LineDirection {
                direction: "outbound".to_string(),
                headsign: None,
                stations: vec![station()],
            }],
            branches: vec![],
        };
        let situations = || disruptions::SituationsView {
            state,
            as_of,
            current: vec![situation()],
            upcoming: vec![],
        };
        let frequency = read::LineFrequency {
            date: "2026-11-01".parse().unwrap(),
            directions: vec![],
            outside_horizon: false,
        };
        for frequency in [None, Some(frequency)] {
            let body = TransitLineDetailResponse {
                line: detail(),
                status: status(),
                situations: situations(),
                frequency: frequency.clone(),
                status_source: "situations",
            };
            assert_eq!(
                v(&body),
                legacy(
                    &detail(),
                    &[
                        ("status", v(&status())),
                        ("situations", v(&situations())),
                        ("frequency", v(&frequency)),
                        ("statusSource", json!("situations")),
                    ]
                )
            );
        }

        // A situation.
        let situation_detail = || disruptions::SituationDetailView {
            situation: situation(),
            state: disruptions::SituationState::Active,
            severity: 6,
            severity_description: "Minor Delays".to_string(),
            affects: vec![],
            first_seen_at: at("2026-11-01T06:00:00Z"),
            updated_at: at("2026-11-01T07:00:00Z"),
            ended_at: None,
            validity_ended_at: None,
        };
        assert_eq!(
            v(&TransitSituationDetailResponse {
                situation: situation_detail(),
                status: TransitStatusAsOf { state, as_of },
            }),
            legacy(&situation_detail(), &[("status", status_json.clone())])
        );

        // A timetable and a board: scheduled only.
        let scheduled = [("realtime", json!(false)), ("kind", json!("scheduled"))];
        let timetable = || read::LineTimetable {
            date: "2026-11-01".parse().unwrap(),
            direction: "inbound".to_string(),
            branch: None,
            stations: vec![station()],
            trips: vec![read::TimetableTrip {
                trip_id: "t1".to_string(),
                headsign: Some("Bury".to_string()),
                times: vec![Some("08:00".to_string()), None],
            }],
            outside_horizon: true,
        };
        assert_eq!(
            v(&TransitLineTimetableResponse {
                timetable: timetable(),
                scheduled: SCHEDULED_ONLY,
            }),
            legacy(&timetable(), &scheduled)
        );
        let board = || read::Board {
            date: "2026-11-01".parse().unwrap(),
            departures: vec![read::BoardRow {
                scheduled_departure: "08:00".to_string(),
                trip_id: "t1".to_string(),
                line: Some(line()),
                destination: "Bury".to_string(),
                platform_id: "p1".to_string(),
                platform: None,
                replacement_bus: false,
            }],
            next_cursor: Some("c".to_string()),
            outside_horizon: false,
        };
        assert_eq!(
            v(&TransitBoardResponse {
                board: board(),
                scheduled: SCHEDULED_ONLY,
            }),
            legacy(&board(), &scheduled)
        );

        // The stops, and a stop.
        let stop = || read::StopSummary {
            id: "9400ZZMAPIC".to_string(),
            name: "Piccadilly".to_string(),
            lat: Some(53.477),
            lon: None,
            lines: vec!["blue".to_string()],
            rail_links: vec![],
        };
        assert_eq!(
            v(&TransitStopsResponse {
                stops: vec![stop()]
            }),
            json!({ "stops": [v(&stop())] })
        );
        let stop_detail = || read::StopDetail {
            stop: stop(),
            platforms: vec![read::Platform {
                id: "p1".to_string(),
                indicator: Some("A".to_string()),
            }],
        };
        let first_last = || {
            vec![read::StopFirstLast {
                line: line(),
                direction: "outbound".to_string(),
                towards: None,
                first: "05:30".to_string(),
                last: "23:50".to_string(),
            }]
        };
        assert_eq!(
            v(&TransitStopDetailResponse {
                stop: stop_detail(),
                notices: vec![situation()],
                first_last: first_last(),
            }),
            legacy(
                &stop_detail(),
                &[
                    ("notices", json!([v(&situation())])),
                    ("firstLast", v(&first_last())),
                ]
            )
        );
        assert_eq!(
            v(&TransitRailLinksResponse { links: vec![] }),
            json!({ "links": [] })
        );
    }

    #[test]
    fn the_default_timetable_follows_the_evening_past_midnight() {
        for (now, date, from) in [
            ("2027-01-09T23:30:00Z", "2027-01-09", 22),
            // After midnight, still Saturday's trams, until 04:00.
            ("2027-01-10T00:20:00Z", "2027-01-09", 23),
            ("2027-01-10T03:59:00Z", "2027-01-09", 26),
            ("2027-01-10T04:00:00Z", "2027-01-10", 3),
            // The clocks go back at 02:00: 01:30 twice, then 02:30.
            ("2026-10-25T00:30:00Z", "2026-10-24", 24),
            ("2026-10-25T01:30:00Z", "2026-10-24", 24),
            ("2026-10-25T02:30:00Z", "2026-10-24", 25),
            // They go forward at 01:00: 00:30, then 02:30.
            ("2027-03-28T00:30:00Z", "2027-03-27", 23),
            ("2027-03-28T01:30:00Z", "2027-03-27", 25),
        ] {
            assert_eq!(
                default_timetable_start("metrolink", common::zone::london_local(at(now))),
                (date.parse().unwrap(), from * 3600),
                "{now}"
            );
        }
        // TfL's new day starts at 03:00.
        for (now, date, from) in [
            ("2027-01-10T02:59:00Z", "2027-01-09", 25),
            ("2027-01-10T03:00:00Z", "2027-01-10", 2),
        ] {
            assert_eq!(
                default_timetable_start("tfl", common::zone::london_local(at(now))),
                (date.parse().unwrap(), from * 3600),
                "{now}"
            );
        }
    }

    #[test]
    fn hhmm_parses_to_a_timetable_day() {
        assert_eq!(parse_hhmm("07:05"), Some(7 * 3600 + 300));
        assert_eq!(parse_hhmm("25:00"), Some(25 * 3600));
        for bad in ["7", "07:60", "48:00", "x:00", "007:00"] {
            assert_eq!(parse_hhmm(bad), None, "{bad}");
        }
    }
}

/// The routes against a live database, with a seeded test network
/// (`ds_store::test_support::transit`).
#[cfg(test)]
mod db_tests {
    use axum::body::Body;
    use axum::http::Request;
    use ds_store::test_support::transit::{A, B, cleanup, seed};
    use serde_json::{Value, json};
    use tower::ServiceExt;

    use super::*;

    const NETWORK: &str = "test-api";

    fn app(pool: sqlx::PgPool, networks: &[&str]) -> App {
        let app = crate::test_support::inert_app(pool);
        let mut state = std::sync::Arc::try_unwrap(app).unwrap_or_else(|_| unreachable!());
        state.config.transit_networks = networks.iter().map(|n| (*n).to_owned()).collect();
        std::sync::Arc::new(state)
    }

    async fn get(app: &App, uri: &str) -> (StatusCode, Option<String>, Value) {
        let router: axum::Router = Router::new().merge(router()).with_state(app.clone());
        let response = router
            .oneshot(Request::builder().uri(uri).body(Body::empty()).unwrap())
            .await
            .unwrap();
        let status = response.status();
        let cache = response
            .headers()
            .get(header::CACHE_CONTROL)
            .and_then(|v| v.to_str().ok())
            .map(str::to_owned);
        let bytes = axum::body::to_bytes(response.into_body(), 1 << 20)
            .await
            .unwrap();
        let body = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
        (status, cache, body)
    }

    #[tokio::test]
    #[ignore = "requires DATABASE_URL (a migrated database)"]
    async fn every_route_is_404_until_the_network_is_served() {
        let pool = ds_store::test_support::connect().await;
        let today = NaiveDate::from_ymd_opt(2026, 10, 14).unwrap();
        seed(&pool, NETWORK, today).await;
        let dark = app(pool.clone(), &[]);
        let (status, _, body) = get(&dark, "/transit/networks").await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body, json!({ "networks": [] }));
        for uri in [
            format!("/transit/{NETWORK}"),
            format!("/transit/{NETWORK}/lines/blue"),
            format!("/transit/{NETWORK}/lines/blue/timetable"),
            format!("/transit/{NETWORK}/stops"),
            format!("/transit/{NETWORK}/stops/{A}"),
            format!("/transit/{NETWORK}/stops/{A}/departures"),
            format!("/transit/{NETWORK}/situations/S1"),
        ] {
            assert_eq!(get(&dark, &uri).await.0, StatusCode::NOT_FOUND, "{uri}");
        }
        cleanup(&pool, NETWORK).await;
    }

    #[tokio::test]
    #[ignore = "requires DATABASE_URL (a migrated database)"]
    async fn a_served_network_answers_with_scheduled_data() {
        let pool = ds_store::test_support::connect().await;
        let today = NaiveDate::from_ymd_opt(2026, 10, 14).unwrap();
        seed(&pool, NETWORK, today).await;
        let lit = app(pool.clone(), &[NETWORK, "other"]);

        let (status, cache, body) = get(&lit, "/transit/networks").await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(cache.as_deref(), Some(NETWORKS_CACHE));
        assert_eq!(body["networks"][0]["id"], NETWORK);
        assert_eq!(body["networks"].as_array().unwrap().len(), 1);

        let (_, _, body) = get(&lit, &format!("/transit/{NETWORK}")).await;
        assert_eq!(body["lines"][0]["id"], format!("{NETWORK}:blue"));
        assert_eq!(body["attribution"]["licence"], "OGL-UK-3.0");

        let (status, _, body) = get(&lit, &format!("/transit/{NETWORK}/lines/blue")).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["directions"][0]["stations"][0]["id"], A);
        assert_eq!(body["mode"], "tram");
        assert_eq!(body["statusLineId"], format!("{NETWORK}:blue"));
        assert_eq!(body["statusSource"], "situations");

        // The frequency summary (the TfL design §8.3): outbound from A at
        // 06:00, 07:00, 23:50 and 00:10; inbound from B at 07:30.
        let (_, _, body) = get(&lit, &format!("/transit/{NETWORK}/lines/blue?date={today}")).await;
        let frequency = &body["frequency"];
        assert_eq!(frequency["outsideHorizon"], false);
        let outbound = &frequency["directions"][0];
        assert_eq!(outbound["direction"], "outbound");
        assert_eq!(outbound["station"]["id"], A);
        assert_eq!(
            (outbound["first"].as_str(), outbound["last"].as_str()),
            (Some("06:00"), Some("00:10"))
        );
        let late = outbound["bands"]
            .as_array()
            .unwrap()
            .iter()
            .find(|b| b["band"] == "late")
            .unwrap();
        assert_eq!(late["departures"], 2);
        assert_eq!(late["minGapMinutes"], 20);
        assert_eq!(frequency["directions"][1]["station"]["id"], B);
        assert_eq!(frequency["directions"][1]["first"], "07:30");
        let far = today.checked_add_days(chrono::Days::new(30)).unwrap();
        let (_, _, body) = get(&lit, &format!("/transit/{NETWORK}/lines/blue?date={far}")).await;
        assert_eq!(body["frequency"]["outsideHorizon"], true);
        // The path takes the local id, not the public one.
        let (status, _, _) = get(&lit, &format!("/transit/{NETWORK}/lines/{NETWORK}:blue")).await;
        assert_eq!(status, StatusCode::NOT_FOUND);

        let (status, cache, body) = get(
            &lit,
            &format!("/transit/{NETWORK}/stops/{A}/departures?date={today}&after=00:00"),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(cache.as_deref(), Some(SHORT_CACHE));
        assert_eq!(body["realtime"], false);
        assert_eq!(body["kind"], "scheduled");
        let row = body["departures"][0].as_object().unwrap();
        for absent in [
            "expected",
            "expectedDeparture",
            "delay",
            "cancelled",
            "status",
        ] {
            assert!(!row.contains_key(absent), "a scheduled row has no {absent}");
        }
        assert_eq!(row["tripId"], "T2450");

        let (status, _, body) = get(
            &lit,
            &format!("/transit/{NETWORK}/lines/blue/timetable?date={today}&from=06:00&to=09:00"),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["trips"].as_array().unwrap().len(), 2);
        assert_eq!(body["realtime"], false);

        let (status, _, _) = get(
            &lit,
            &format!("/transit/{NETWORK}/lines/blue/timetable?direction=up"),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        let (status, _, body) = get(&lit, &format!("/transit/{NETWORK}/stops")).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["stops"].as_array().unwrap().len(), 2);
        let (status, _, _) = get(&lit, &format!("/transit/{NETWORK}/stops/nope")).await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        cleanup(&pool, NETWORK).await;
    }

    #[tokio::test]
    #[ignore = "requires DATABASE_URL (a migrated database)"]
    async fn just_after_midnight_the_timetable_is_the_evening_befores() {
        const NIGHT: &str = "test-night";
        let pool = ds_store::test_support::connect().await;
        let wednesday = NaiveDate::from_ymd_opt(2026, 10, 14).unwrap();
        seed(&pool, NIGHT, wednesday).await;
        let app = app(pool.clone(), &[NIGHT]);
        let _pin = crate::routes::pin_london_now_for_tests("2026-10-14T23:20:00Z".parse().unwrap());
        // 00:20 on Thursday: Wednesday's last trams, not Thursday's first.
        let (status, _, body) = get(&app, &format!("/transit/{NIGHT}/lines/blue/timetable")).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["date"], "2026-10-14");
        let trips: Vec<&str> = body["trips"]
            .as_array()
            .unwrap()
            .iter()
            .map(|t| t["tripId"].as_str().unwrap())
            .collect();
        assert_eq!(trips, ["T2350", "T2450"]);
        // A date asked for keeps its own clock's hour, not the night's.
        let uri = format!("/transit/{NIGHT}/lines/blue/timetable?date=2026-10-14&to=07:00");
        let (_, _, body) = get(&app, &uri).await;
        assert_eq!(body["trips"][0]["tripId"], "T0600");
        cleanup(&pool, NIGHT).await;
    }

    /// The `TfL` design §7, §8.2: the `tfl` network's lines take `TfL`'s own
    /// status (`tfl-<line>` rows, `ingest_freshness('tfl')`), pin by that
    /// id, have no situations, and the network lists `TfL`'s National Rail
    /// catalogue lines.
    #[tokio::test]
    #[ignore = "requires DATABASE_URL (a migrated database)"]
    async fn tfl_lines_take_tfls_own_status() {
        let pool = ds_store::test_support::connect().await;
        let today = NaiveDate::from_ymd_opt(2026, 10, 14).unwrap();
        seed(&pool, "tfl", today).await;
        let owner = ds_store::test_support::schedule_fixture_pool(&pool).await;
        sqlx::query(
            "INSERT INTO line_status (line_id, name, mode_name, operators, statuses, source) \
             VALUES ('tfl-blue', 'Blue', 'tube', '{TfL}', \
               '[{\"severity\": 9, \"reason\": \"Signal failure\", \"validity\": \
                 {\"from_date\": \"2026-10-14T00:00:00Z\", \"to_date\": null, \"is_now\": true}}]', 'tfl') \
             ON CONFLICT (line_id) DO UPDATE SET statuses = EXCLUDED.statuses, source = 'tfl'",
        )
        .execute(&owner)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO ingest_freshness (source, fetched_at) VALUES ('tfl', now()) \
             ON CONFLICT (source) DO UPDATE SET fetched_at = now()",
        )
        .execute(&owner)
        .await
        .unwrap();
        let mut lit = app(pool.clone(), &["tfl"]);
        std::sync::Arc::get_mut(&mut lit).unwrap().config.lines = ds_lines::embedded().unwrap();

        let (status, _, body) = get(&lit, "/transit/tfl").await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["statusSource"], "tfl");
        assert_eq!(body["status"]["state"], "current");
        let line = &body["lines"][0];
        assert_eq!(line["statusLineId"], "tfl-blue");
        assert_eq!(line["status"]["state"], "current");
        assert_eq!(line["status"]["statuses"][0]["description"], "Minor Delays");
        let national_rail: Vec<&str> = body["nationalRailLines"]
            .as_array()
            .unwrap()
            .iter()
            .map(|l| l["id"].as_str().unwrap())
            .collect();
        assert!(
            national_rail.contains(&"elizabeth-line"),
            "{national_rail:?}"
        );
        assert!(
            national_rail.contains(&"overground-mildmay"),
            "{national_rail:?}"
        );

        // TfL's stop-area spelling reaches the station (the TfL design §8.4),
        // with its first and last departures of the day.
        let (status, _, body) = get(
            &lit,
            &format!("/transit/tfl/stops/940GZZTTAAA?date={today}"),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["id"], A);
        let first_last = &body["firstLast"][0];
        assert_eq!(first_last["line"]["id"], "tfl:blue");
        assert_eq!(first_last["direction"], "outbound");
        assert_eq!(first_last["towards"], "Bbb");
        assert_eq!(
            (first_last["first"].as_str(), first_last["last"].as_str()),
            (Some("06:00"), Some("00:10"))
        );
        let (status, _, body) = get(
            &lit,
            &format!("/transit/tfl/stops/940GZZTTAAA/departures?date={today}&after=06:00"),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["departures"][0]["tripId"], "T0600");
        // Another network keeps its own spelling only.
        let (_, _, body) = get(&lit, "/transit/tfl/lines/blue").await;
        assert_eq!(body["statusSource"], "tfl");
        assert_eq!(body["branches"][0]["id"], "outbound-1");
        assert_eq!(body["status"]["statuses"][0]["reason"], "Signal failure");
        assert_eq!(
            body["situations"]["current"].as_array().unwrap().as_slice(),
            [] as [Value; 0]
        );

        sqlx::query("DELETE FROM line_status WHERE line_id = 'tfl-blue'")
            .execute(&owner)
            .await
            .unwrap();
        cleanup(&pool, "tfl").await;
    }

    /// Plan 5.1: a National Rail station's linked tram stops, only from
    /// served networks; and the stop's own link names the station.
    #[tokio::test]
    #[ignore = "requires DATABASE_URL (a migrated database)"]
    async fn rail_links_come_from_served_networks_only() {
        let pool = ds_store::test_support::connect().await;
        let today = NaiveDate::from_ymd_opt(2026, 10, 14).unwrap();
        seed(&pool, NETWORK, today).await;

        let lit = app(pool.clone(), &[NETWORK]);
        let (status, cache, body) = get(&lit, "/transit/rail-links?crs=ZZT").await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(cache.as_deref(), Some(LONG_CACHE));
        let links = body["links"].as_array().unwrap();
        assert_eq!(links.len(), 1);
        assert_eq!(links[0]["network"], NETWORK);
        assert_eq!(links[0]["stopId"], A);
        assert_eq!(links[0]["kind"], "interchange");
        // Lower case is accepted; a CRS with no link is an empty list.
        let (_, _, body) = get(&lit, "/transit/rail-links?crs=zzt").await;
        assert_eq!(body["links"].as_array().unwrap().len(), 1);
        let (_, _, body) = get(&lit, "/transit/rail-links?crs=KGX").await;
        assert_eq!(body, json!({ "links": [] }));
        let (status, _, _) = get(&lit, "/transit/rail-links?crs=KGXX").await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        let (_, _, body) = get(&lit, &format!("/transit/{NETWORK}/stops/{A}")).await;
        assert_eq!(body["railLinks"][0]["crs"], "ZZT");
        assert!(
            body["railLinks"][0]
                .as_object()
                .unwrap()
                .contains_key("stationName")
        );

        // Dark: nothing, not a 404 (the station page asks for every CRS).
        let dark = app(pool.clone(), &[]);
        let (status, _, body) = get(&dark, "/transit/rail-links?crs=ZZT").await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body, json!({ "links": [] }));
        cleanup(&pool, NETWORK).await;
    }

    /// Plan 4.5: status and situations by the situations' freshness, the
    /// stop notices, and the situations listing's order.
    #[tokio::test]
    #[ignore = "requires DATABASE_URL (a migrated database)"]
    async fn status_follows_the_situations_freshness() {
        use ds_store::test_support::transit::{apply_situations, set_situations_as_of, situation};

        let pool = ds_store::test_support::connect().await;
        let today = NaiveDate::from_ymd_opt(2026, 10, 14).unwrap();
        seed(&pool, NETWORK, today).await;
        let lit = app(pool.clone(), &[NETWORK]);

        // Missing: no status at all.
        let (_, _, body) = get(&lit, &format!("/transit/{NETWORK}")).await;
        assert_eq!(body["status"]["state"], "none");
        assert_eq!(body["lines"][0]["status"]["state"], "none");
        let (status, cache, body) = get(&lit, &format!("/transit/{NETWORK}/situations")).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(cache.as_deref(), Some(SHORT_CACHE));
        assert_eq!(body["state"], "none");

        // Fresh: a delay on blue naming stop B, a later one, and an
        // upcoming one.
        let now = Utc::now();
        let mut upcoming = situation("S3", "blue", "suspended", None, now);
        upcoming.validity[0].start = now + chrono::TimeDelta::days(2);
        let mut later = situation("S2", "blue", "delayed", None, now);
        later.validity[0].start = now - chrono::TimeDelta::minutes(10);
        apply_situations(
            &pool,
            NETWORK,
            vec![
                situation("S1", "blue", "delayed", Some(B), now),
                later,
                upcoming,
            ],
            now,
        )
        .await;
        let (_, _, body) = get(&lit, &format!("/transit/{NETWORK}")).await;
        assert_eq!(body["status"]["state"], "current");
        let line_status = &body["lines"][0]["status"];
        assert_eq!(line_status["state"], "current");
        assert_eq!(line_status["statuses"][0]["severity"], 9);
        assert_eq!(line_status["statuses"][0]["description"], "Minor Delays");
        assert_eq!(line_status["upcoming"][0]["situationId"], "S3");

        let (_, cache, body) = get(&lit, &format!("/transit/{NETWORK}/lines/blue")).await;
        assert_eq!(cache.as_deref(), Some(SHORT_CACHE));
        assert_eq!(body["status"]["state"], "current");
        let ids = |list: &Value| -> Vec<String> {
            list.as_array()
                .unwrap()
                .iter()
                .map(|s| s["id"].as_str().unwrap().to_owned())
                .collect()
        };
        assert_eq!(ids(&body["situations"]["current"]), ["S1", "S2"]);
        assert_eq!(ids(&body["situations"]["upcoming"]), ["S3"]);
        assert_eq!(
            body["situations"]["current"][0]["lines"][0],
            format!("{NETWORK}:blue")
        );
        assert_eq!(
            body["situations"]["current"][0]["advice"][0],
            "Allow extra time."
        );

        let (_, _, body) = get(&lit, &format!("/transit/{NETWORK}/situations")).await;
        assert_eq!(ids(&body["current"]), ["S1", "S2"]);
        assert_eq!(ids(&body["upcoming"]), ["S3"]);

        let (_, _, body) = get(&lit, &format!("/transit/{NETWORK}/stops/{B}")).await;
        assert_eq!(ids(&body["notices"]), ["S1"]);
        let (_, _, body) = get(&lit, &format!("/transit/{NETWORK}/stops/{A}")).await;
        assert_eq!(
            body["notices"].as_array().unwrap().as_slice(),
            [] as [Value; 0]
        );

        // Stale: "unavailable" with its as-of time, and nothing listed.
        let stale = now - chrono::TimeDelta::minutes(45);
        set_situations_as_of(&pool, NETWORK, Some(stale)).await;
        let (_, _, body) = get(&lit, &format!("/transit/{NETWORK}")).await;
        assert_eq!(body["status"]["state"], "unavailable");
        let line_status = &body["lines"][0]["status"];
        assert_eq!(line_status["state"], "unavailable");
        assert!(line_status["asOf"].is_string());
        assert_eq!(
            line_status["statuses"].as_array().unwrap().as_slice(),
            [] as [Value; 0]
        );
        let (_, _, body) = get(&lit, &format!("/transit/{NETWORK}/situations")).await;
        assert_eq!(body["state"], "unavailable");
        assert_eq!(
            body["current"].as_array().unwrap().as_slice(),
            [] as [Value; 0]
        );
        let (_, _, body) = get(&lit, &format!("/transit/{NETWORK}/stops/{B}")).await;
        assert_eq!(
            body["notices"].as_array().unwrap().as_slice(),
            [] as [Value; 0]
        );

        set_situations_as_of(&pool, NETWORK, None).await;
        let (_, _, body) = get(&lit, &format!("/transit/{NETWORK}/lines/blue")).await;
        assert_eq!(body["status"]["state"], "none");

        // Dark: the situations route is 404 like the rest.
        let dark = app(pool.clone(), &[]);
        let (status, _, _) = get(&dark, &format!("/transit/{NETWORK}/situations")).await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        cleanup(&pool, NETWORK).await;
    }

    /// A situation's own page: active, upcoming, then ended (kept, and no
    /// longer listed anywhere else); unknown ids and dark networks 404.
    #[tokio::test]
    #[ignore = "requires DATABASE_URL (a migrated database)"]
    async fn a_situation_has_its_own_detail_until_a_week_after_it_ends() {
        use ds_store::test_support::transit::{apply_situations, situation};

        let pool = ds_store::test_support::connect().await;
        let today = NaiveDate::from_ymd_opt(2026, 10, 14).unwrap();
        seed(&pool, NETWORK, today).await;
        let lit = app(pool.clone(), &[NETWORK]);

        let now = Utc::now();
        let mut upcoming = situation("S3", "blue", "suspended", None, now);
        upcoming.validity[0].start = now + chrono::TimeDelta::days(2);
        upcoming.planned = true;
        apply_situations(
            &pool,
            NETWORK,
            vec![situation("S1", "blue", "delayed", Some(B), now), upcoming],
            now,
        )
        .await;

        let uri = |id: &str| format!("/transit/{NETWORK}/situations/{id}");
        let (status, cache, body) = get(&lit, &uri("S1")).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(cache.as_deref(), Some(SHORT_CACHE));
        assert_eq!(body["id"], "S1");
        assert_eq!(body["state"], "active");
        assert_eq!(body["summary"], "Summary S1");
        assert_eq!(body["severity"], 9);
        assert_eq!(body["severityDescription"], "Minor Delays");
        assert_eq!(body["affects"][0]["id"], format!("{NETWORK}:blue"));
        assert_eq!(body["affects"][0]["severity"], 9);
        assert_eq!(body["stops"][0], B);
        assert_eq!(body["advice"][0], "Allow extra time.");
        assert_eq!(body["status"]["state"], "current");
        assert!(body["firstSeenAt"].is_string());
        assert!(body["endedAt"].is_null());

        let (_, _, body) = get(&lit, &uri("S3")).await;
        assert_eq!(body["state"], "upcoming");
        assert_eq!(body["planned"], true);
        assert!(body["starts"].is_string());
        assert_eq!(body["severity"], 2, "suspended");

        // S1 ends: its page says so, and the listings drop it.
        let later = now + chrono::TimeDelta::seconds(1);
        apply_situations(
            &pool,
            NETWORK,
            vec![situation("S3", "blue", "suspended", None, now)],
            later,
        )
        .await;
        let (status, _, body) = get(&lit, &uri("S1")).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["state"], "ended");
        assert!(body["endedAt"].is_string());
        let (_, _, body) = get(&lit, &format!("/transit/{NETWORK}/situations")).await;
        assert!(
            body["current"]
                .as_array()
                .unwrap()
                .iter()
                .all(|s| s["id"] != "S1")
        );

        for missing in [uri("NOPE"), uri("%01")] {
            assert_eq!(
                get(&lit, &missing).await.0,
                StatusCode::NOT_FOUND,
                "{missing}"
            );
        }
        let dark = app(pool.clone(), &[]);
        assert_eq!(get(&dark, &uri("S3")).await.0, StatusCode::NOT_FOUND);
        cleanup(&pool, NETWORK).await;
    }
}
