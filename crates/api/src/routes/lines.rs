//! `/public/lines`: enumerate official + custom lines. `GET /lines` and
//! `GET /lines/{id}/definition` are unauthenticated — see
//! `docs/superpowers/specs/2026-07-09-custom-lines-and-blended-stats-design.md`'s
//! Non-goals for the original reasoning. Custom-line *writes*
//! (`create_line`/`update_line`/`delete_line`) are no longer part of that
//! "yet" — they require `AuthenticatedUser` and are ownership-scoped (see
//! `crate::data::custom_lines::update_custom_line`/`delete_custom_line`),
//! as of the commit that closed that doc's "yet". `GET /lines/{id}` now
//! requires `AuthenticatedUser` too and only ever returns the caller's own
//! custom line — a 404 covers "doesn't exist," "exists but owned by
//! someone else," and "exists but is a legacy NULL-owner row" alike, all
//! indistinguishable to an external observer (see `get_line`), so there's
//! no longer an `isOwner` flag for the frontend to branch on: any `200`
//! from this endpoint is by construction the real owner's own line.

use std::collections::{HashMap, HashSet};

use axum::Json;
use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use serde::{Deserialize, Serialize};

use crate::app::{App, Router};
use crate::auth::{AuthenticatedUser, OptionalAuthenticatedUser};
use crate::data::{
    custom_lines::{self, NewCustomLine},
    queries,
    trains::{self, PublicTrainState},
};
use crate::render::{LineDueJson, LineMembershipJson, ScheduleRouteEndpoints, line_train_json};

pub fn router() -> Router {
    Router::new()
        .route("/lines", axum::routing::get(list_lines).post(create_line))
        .route(
            "/lines/{id}",
            axum::routing::get(get_line)
                .put(update_line)
                .delete(delete_line),
        )
        .route(
            "/lines/{id}/definition",
            axum::routing::get(get_line_definition),
        )
        .route(
            "/lines/{id}/schedule",
            axum::routing::get(get_line_schedule),
        )
        .route("/lines/{id}/trains", axum::routing::get(get_line_trains))
        .route(
            "/lines/{id}/timetable",
            axum::routing::get(get_line_timetable),
        )
}

#[derive(Debug, Serialize, ts_rs::TS)]
pub(crate) struct LineSummary {
    id: String,
    name: String,
    category: String,
    operators: Vec<String>,
    #[ts(as = "crate::ts_values::LineSource")]
    source: &'static str,
}

/// Full custom-line record, returned by `GET /lines/{id}` to pre-populate
/// an edit form. `LineSummary` (above) is deliberately a smaller
/// projection used by the list endpoint for both catalogue and custom
/// lines — it lacks `stations`/`headcodePrefixes`/`destinationCrsFilter`,
/// which only exist for custom lines and are exactly what an edit form
/// needs to pre-fill.
///
/// `isOwner` exists again, and this is load-bearing. The 2026-08-31
/// privacy hardening removed it on the (then true) grounds that "a `200`
/// from this endpoint is by construction always the real owner's own
/// line." Custom-line group sharing
/// (docs/superpowers/specs/2026-09-12-custom-line-group-sharing-design.md)
/// made that false: a granted group member now gets a `200` here too, with
/// the same full detail (§3.5 -- full detail or nothing; a custom line has
/// no private per-viewer overlay to withhold). `frontend/app/lines/[id]/page.tsx`
/// had come to use "did `getCustomLine` succeed" as its ownership gate for
/// the Edit/Delete controls, so without this flag a granted member would
/// be shown mutation controls for someone else's line whose only possible
/// outcome is a `404`. The backend is still the authority
/// (`update_line`/`delete_line` are completely grant-blind and unchanged);
/// this is the "never render a control that can only fail" half.
///
/// `sharedWithGroups` is populated ONLY when `isOwner` is true, and is
/// `[]` for every other caller -- that, not a query-level scope, is what
/// keeps a fellow group member from learning which OTHER groups the owner
/// shared this line into (design §3.5). For the owner it lists every group
/// the line is currently granted into, including one they have since left
/// (which keeps its grant, per §2.7) -- hiding a live grant from the
/// person entitled to revoke it would be the real privacy failure. See
/// `groups::groups_shared_with_line`.
#[derive(Debug, Serialize, ts_rs::TS)]
#[serde(rename_all = "camelCase")]
pub(crate) struct CustomLineDetail {
    id: String,
    name: String,
    operators: Vec<String>,
    stations: Vec<String>,
    headcode_prefixes: Vec<String>,
    destination_crs_filter: Vec<String>,
    is_owner: bool,
    shared_with_groups: Vec<crate::data::groups::LineGroupRef>,
}

/// Minimal cross-source projection — just enough to answer "what stations
/// and operators does this line cover", for both catalogue and custom
/// lines alike. Deliberately separate from `CustomLineDetail`/`get_line`:
/// that endpoint is custom-only by design (its 404-for-a-catalogue-id
/// behavior is how the frontend detail page tells custom and catalogue
/// lines apart — see `frontend/app/lines/[id]/page.tsx`'s `isCustom`
/// check), so extending it to also serve catalogue lines would silently
/// break that detection instead of adding a tooltip.
#[derive(Debug, Serialize, ts_rs::TS)]
#[serde(rename_all = "camelCase")]
pub(crate) struct LineDefinitionSummary {
    stations: Vec<String>,
    operators: Vec<String>,
}

#[derive(Debug, Deserialize)]
struct ScheduleQuery {
    date: Option<chrono::NaiveDate>,
    /// Optional train-membership filter (`line`, `line,shared`, `all`, or
    /// any comma list of `line`/`shared`/`touch`) -- see [`parse_scope`].
    /// Absent: every entry, exactly as before the filter existed.
    scope: Option<String>,
}

/// `GET /public/lines/{id}/trains`' query: [`ScheduleQuery`]'s two fields,
/// plus the opt-in `view=summary` and its parameters (see
/// [`super::line_trains_summary`]). The summary parameters are only read
/// with `view=summary`; the default response ignores them, as it always
/// ignored unknown parameters.
#[derive(Debug, Deserialize)]
struct LineTrainsQuery {
    date: Option<chrono::NaiveDate>,
    scope: Option<String>,
    /// `summary` for the slim windowed view; absent or `full` for the
    /// default (unchanged) response.
    view: Option<String>,
    from: Option<String>,
    to: Option<String>,
    direction: Option<String>,
    at: Option<String>,
    limit: Option<String>,
}

/// Response header naming whether a requested `?scope=` filter was applied:
/// `true`, or `false` when the line's population predates train membership
/// (published by a `schedule-reference` without it) and so came back whole.
/// Only sent when `?scope=` was given. A header, not a body field, because
/// both routes' bodies are bare arrays whose default shape must not change.
pub(crate) const SCOPE_APPLIED_HEADER: &str = "x-scope-applied";

/// The train-membership scopes `?scope=` names, as stored in a population
/// entry's `scope` (see docs/superpowers/specs/2026-10-06-line-membership-design.md):
/// `line` (the line's own trains), `shared` (run a stretch of it), `touch`
/// (only touch it). `all` is all three. The line page asks for
/// `line,shared`. `Ok(None)` when absent (no filtering); `Err` for an
/// empty or unknown value (a 400).
fn parse_scope(raw: Option<&str>) -> Result<Option<Vec<String>>, String> {
    const SCOPES: [&str; 3] = ["line", "shared", "touch"];
    let Some(raw) = raw else {
        return Ok(None);
    };
    let mut out: Vec<String> = Vec::new();
    for part in raw.split(',').map(str::trim) {
        let names: &[&str] = if part.eq_ignore_ascii_case("all") {
            &SCOPES
        } else if let Some(name) = SCOPES.iter().find(|s| part.eq_ignore_ascii_case(s)) {
            std::slice::from_ref(name)
        } else {
            return Err(format!(
                "invalid scope {part:?}: use line, shared, touch (comma-separated) or all"
            ));
        };
        for name in names {
            if !out.iter().any(|o| o == name) {
                out.push((*name).to_string());
            }
        }
    }
    Ok(Some(out))
}

/// Resolves the effective service date for `GET /lines/{id}/schedule`:
/// the caller's explicit `?date=`, or `today` if omitted. Factored out as
/// a pure function so the "default to today" decision is testable without
/// a clock or a database -- same rationale as
/// `routes::reference::sanitize_query`.
fn resolve_schedule_date(
    requested: Option<chrono::NaiveDate>,
    today: chrono::NaiveDate,
) -> chrono::NaiveDate {
    requested.unwrap_or(today)
}

/// `GET /public/lines/{id}/schedule?date=`: the full CIF-derived stopping
/// pattern for every service on line `id`, for one rail day -- read
/// straight off `schedule_line_population` (`queries::get_schedule_line_population`).
/// See docs/superpowers/specs/2026-09-05-mcp-deeper-api-integration-design.md
/// Decision 3.
///
/// Deliberately does NOT check `app.config.lines`/`custom_lines` first the
/// way `get_line_definition` does: `schedule_line_population` is keyed
/// purely by whatever `line_id` string `schedule-reference` published
/// under, with no foreign key to either catalogue or custom lines, so
/// there is nothing to disambiguate here -- an unknown, custom, or
/// not-yet-published catalogue `id` alike simply 404 for the same reason
/// ("no row for this key"), which is the same honesty split
/// `get_station_schedule_departures` already draws for
/// `schedule_network_departures`.
///
/// The response body is `schedule_line_population.population` relayed
/// completely unprocessed: `api` has no dependency on the `schedule-query`
/// crate (the crate that defines `LinePopulationEntry`/`CallingPoint`) at
/// all, so its JSON keys are that crate's own `snake_case` field names
/// (`uid`, `calling_points`, `booked_arrival`, `booked_departure`,
/// `is_half_minute_arrival`, `is_half_minute_departure`, `tiploc`, `kind`),
/// NOT this crate's usual camelCase convention.
///
/// This is a deliberate choice, reconsidered (not just carried over
/// unquestioned) at implementation time: this crate's `render.rs::schedule_departure_json`
/// shows there IS a precedent for hand-renaming an opaque, undeserialized
/// JSON value's known fields to camelCase before responding (it does this
/// for `ScheduleDeparture`'s 3 flat fields). That precedent was rejected
/// here for two reasons specific to `LinePopulationEntry`, not out of
/// convenience:
///
/// 1. `LinePopulationEntry` is a nested structure (`calling_points` is an
///    array of `CallingPoint`, itself 6 fields, one of which -- `kind` --
///    is a bare enum with no `#[serde(rename_all)]`, so it already
///    serializes as `"Origin"`/`"Intermediate"`/`"Terminate"`, not
///    camelCase, and would need its own hand-rolled string mapping too if
///    full consistency were the goal). A hand-written recursive
///    `serde_json::Value` transform for that shape is real, untyped,
///    error-prone code -- unlike `schedule_departure_json`'s 3-field flat
///    case, there's no compiler checking the mapping stays exhaustive.
/// 2. A hand-rolled field-rename mapper silently drops any field
///    `schedule-reference` adds to `CallingPoint`/`LinePopulationEntry` in
///    the future (exactly the failure mode `schedule_departure_json`
///    already accepts for its own narrow 3-field case) -- for the
///    "complete, unprocessed CIF stopping pattern" this route promises,
///    silently losing new fields is worse than a documented `snake_case`
///    wart. A raw pass-through survives schema growth in `schedule-query`
///    with zero changes needed here, which is the actual, durable version
///    of Decision 3's "avoid coupling `api` to `schedule-query`'s shape"
///    reasoning -- true whether or not the field names get renamed on the
///    way out.
///
/// So: raw pass-through, `snake_case`, matching this plan's own Global
/// Constraints (`GET /public/stanox-crs` is also `snake_case`, for its own,
/// different reason -- see `routes::stanox_crs`).
/// Thin `routes::lines` adapter over
/// [`custom_lines::caller_may_read_line_id`], mapping its error the way
/// this module's handlers do.
#[expect(
    clippy::ref_option,
    reason = "callers hold the Option by reference in a struct field"
)]
async fn readable_line_id(
    app: &App,
    id: &str,
    user: &Option<AuthenticatedUser>,
) -> Result<bool, (StatusCode, String)> {
    custom_lines::caller_may_read_line_id(&app.database, id, user.as_ref().map(|u| u.id.as_str()))
        .await
        .map_err(internal_error)
}

async fn get_line_schedule(
    State(app): State<App>,
    Path(id): Path<String>,
    Query(query): Query<ScheduleQuery>,
    OptionalAuthenticatedUser(user): OptionalAuthenticatedUser,
) -> Result<axum::response::Response, (StatusCode, String)> {
    // London-local "today", not UTC -- see `routes::trains`'s `london_now`
    // split (a628841) for the original incident: during the 00:00-01:00 BST
    // window a UTC "today" is still yesterday in London, so this route
    // would 404 or serve yesterday's CIF-derived line schedule for the
    // first hour of every service day. `schedule_line_population` is keyed
    // by London rail-day date, never UTC.
    let london_today = super::london_today();
    let service_date = resolve_schedule_date(query.date, london_today);
    // No `custom-` id can reach `schedule_line_population` today: its only
    // producer iterates the static catalogue (`crates/schedule-reference`'s
    // `lines_to_publish`). That is a property of the producer, not of this
    // route -- and "an ungated reader that happens to be safe because of
    // what the writer currently writes" is exactly how
    // `lines_currently_reporting_incident` came to disclose other users'
    // private lines (2026-09-16 custom-line archive research §5c). Gate it
    // here so the invariant lives where the data is read, and refuse with
    // the same 404 an unpublished `(id, date)` already gets.
    if !readable_line_id(&app, &id, &user).await? {
        return Err(no_population(&id, service_date));
    }
    let scopes = parse_scope(query.scope.as_deref()).map_err(|e| (StatusCode::BAD_REQUEST, e))?;
    let found = match &scopes {
        None => queries::get_schedule_line_population(&app.database, &id, service_date)
            .await
            .map_err(internal_error)?
            .map(|population| (population, None)),
        Some(scopes) => {
            queries::get_schedule_line_population_scoped(&app.database, &id, service_date, scopes)
                .await
                .map_err(internal_error)?
                .map(|(population, applied)| (population, Some(applied)))
        }
    };
    let Some((population, scope_applied)) = found else {
        return Err(no_population(&id, service_date));
    };

    // Relayed as Postgres's own JSON text, not decoded into a
    // `serde_json::Value` and re-serialised: a line's population reaches
    // 31 MB of text, and the `Value` round-trip cost several times that in
    // heap per request. Same JSON value; only whitespace/key order differ.
    Ok(with_scope_applied(
        (
            [(axum::http::header::CONTENT_TYPE, "application/json")],
            population,
        ),
        scope_applied,
    ))
}

/// The 404 both line-population routes give for an unknown, unreadable or
/// not-yet-published `(id, date)`.
fn no_population(id: &str, service_date: chrono::NaiveDate) -> (StatusCode, String) {
    (
        StatusCode::NOT_FOUND,
        format!("no CIF-derived schedule population for line {id} on {service_date}"),
    )
}

/// A population entry's field as Postgres rendered it (`(e -> 'x')::text`),
/// wrapped for verbatim embedding in the response; an absent field is JSON
/// `null`, same as the old `entry.get(..).cloned().unwrap_or(Value::Null)`.
/// `RawValue::from_string` re-validates without copying; Postgres's jsonb
/// output is always valid JSON, so the error arm is unreachable in practice.
fn raw_json_or_null(
    text: Option<String>,
) -> Result<Box<serde_json::value::RawValue>, (StatusCode, String)> {
    serde_json::value::RawValue::from_string(text.unwrap_or_else(|| "null".to_string()))
        .map_err(|err| internal_error(err.into()))
}

/// `GET /public/lines/{id}/trains?date=`: every scheduled UID on line `id`
/// for one rail day (from `schedule_line_population`, the same source
/// `get_line_schedule` reads), each paired with its live status from the
/// shared `trains`/`train_current_state` tables where one already exists.
/// See docs/superpowers/specs/2026-09-09-mcp-schedule-data-follow-up-design.md
/// §5.3 for the full design.
///
/// Closes the gap between `get_line_schedule` (schedule only, one line at
/// a time) and `routes::train::get_by_uid_and_date` (schedule + live
/// status, but one train at a time): without this route, "what's running
/// on this line right now" costs one `GET /Train/by-uid` call per
/// scheduled service. This route costs exactly two queries regardless of
/// how many trains the line has: one for the population, one batched
/// `trains::get_public_train_states_for_line` covering every UID in it.
///
/// Same 404 semantics as `get_line_schedule` -- an unknown/not-yet-
/// published `(id, date)` 404s naming both. Unlike `get_by_uid_and_date`,
/// this handler never writes: a UID with no existing `trains` row simply
/// renders `liveStatus: null` (an honest, expected gap -- see the spec's
/// Open question 2), never triggering a `find_or_create_train` upsert.
///
/// `?scope=` (2026-10-06, [`parse_scope`]) filters by train membership in
/// SQL and reports [`SCOPE_APPLIED_HEADER`]; without it the response is
/// exactly what it was before. Each entry also carries its membership
/// fields when the population has them (`LineMembershipJson`). The line
/// page passes `scope=line,shared`; see docs/api-changelog.md.
#[expect(
    clippy::too_many_lines,
    reason = "the default view's one linear pipeline (population, live states, endpoints, modes); the summary view is its own function"
)]
async fn get_line_trains(
    State(app): State<App>,
    Path(id): Path<String>,
    Query(query): Query<LineTrainsQuery>,
    OptionalAuthenticatedUser(user): OptionalAuthenticatedUser,
) -> Result<axum::response::Response, (StatusCode, String)> {
    // Same London-local "today" as `get_line_schedule` above, same reason.
    let london_today = super::london_today();
    let service_date = resolve_schedule_date(query.date, london_today);
    // Same gate, same rationale, same 404 as `get_line_schedule` above --
    // these two routes read the same table off the same caller-supplied id.
    if !readable_line_id(&app, &id, &user).await? {
        return Err(no_population(&id, service_date));
    }
    let scopes = parse_scope(query.scope.as_deref()).map_err(|e| (StatusCode::BAD_REQUEST, e))?;
    if super::line_trains_summary::is_summary_view(query.view.as_deref())? {
        return get_line_trains_summary(&app, &id, service_date, scopes, &query).await;
    }
    // Projected in SQL to exactly what this route reads -- uid, raw
    // calling points, first/last TIPLOC -- instead of materialising the
    // whole population as a `serde_json::Value` (see
    // `queries::list_line_train_entries`).
    let Some(queries::LineTrainEntries { entries, has_scope }) =
        queries::list_line_train_entries(&app.database, &id, service_date, scopes.as_deref())
            .await
            .map_err(internal_error)?
    else {
        return Err(no_population(&id, service_date));
    };
    let uids: Vec<String> = entries.iter().filter_map(|e| e.uid.clone()).collect();
    let service_modes =
        crate::data::schedule_services::modes_for_or_trains(&app.database, service_date, &uids)
            .await;

    let mut live_states =
        trains::get_public_train_states_for_line(&app.database, &uids, service_date)
            .await
            .map_err(internal_error)?;
    crate::data::train_operator::attach_to_public_states(
        &app.database,
        &mut live_states,
        service_date,
    )
    .await;
    crate::data::train_reasons::attach_to_public_states(&app.database, &mut live_states).await;
    let live_by_uid: HashMap<&str, &PublicTrainState> = live_states
        .iter()
        .map(|s| (s.train_uid.as_str(), s))
        .collect();

    // Resolves each entry's schedule-side origin/destination (first/last
    // calling point, TIPLOC -> CRS -> name) so a row can still name its
    // route when `liveStatus` is null or has no schedule match of its own
    // -- see `ScheduleRouteEndpoints`'s own doc comment (2026-09-22 UX
    // review §4.1, "Unknown station" rows). Two batched queries cover every
    // entry on the line regardless of population size, mirroring
    // `live_states`'s own one-query-per-line shape above rather than one
    // per entry.
    let endpoint_tiplocs: Vec<(Option<String>, Option<String>)> = entries
        .iter()
        .map(|e| (e.first_tiploc.clone(), e.last_tiploc.clone()))
        .collect();
    let all_tiplocs: Vec<String> = endpoint_tiplocs
        .iter()
        .flat_map(|(first, last)| [first.clone(), last.clone()])
        .flatten()
        .collect::<HashSet<_>>()
        .into_iter()
        .collect();
    let tiploc_to_crs = queries::crs_for_tiplocs_batch(&app.database, &all_tiplocs)
        .await
        .map_err(internal_error)?;
    // `.filter(queries::is_bookable_crs)` -- see that function's own doc
    // comment: `tiploc_to_crs` (built above from `crs_for_tiplocs_batch`)
    // resolves an X-prefixed Network Rail pseudo-CRS just like a real one,
    // so without this an origin/destination that's really a junction or
    // depot (e.g. `VICTRCR` -> `XVR`) would render as if it were a genuine
    // station on this line's "Trains running today" panel
    // (`ScheduleRouteEndpoints`, below). Blanked to `None` here, the same
    // "treat like unresolved" degrade `journey::stops_from_calling_points`
    // already applies for the single-train journey timeline.
    let crs_of = |tiploc: &Option<String>| -> Option<String> {
        tiploc
            .as_deref()
            .and_then(|t| tiploc_to_crs.get(&t.trim().to_uppercase()).cloned())
            .filter(|crs| queries::is_bookable_crs(crs))
    };
    let endpoint_crs: Vec<(Option<String>, Option<String>)> = endpoint_tiplocs
        .iter()
        .map(|(first, last)| (crs_of(first), crs_of(last)))
        .collect();
    let all_crs: Vec<String> = endpoint_crs
        .iter()
        .flat_map(|(origin, destination)| [origin.clone(), destination.clone()])
        .flatten()
        .collect::<HashSet<_>>()
        .into_iter()
        .collect();
    let crs_to_name = queries::station_names_for_crs_batch(&app.database, &all_crs)
        .await
        .map_err(internal_error)?;
    let name_of = |crs: &Option<String>| -> Option<String> {
        crs.as_deref()
            .and_then(|c| crs_to_name.get(&c.to_uppercase()).cloned())
    };

    let result = entries
        .into_iter()
        .zip(endpoint_crs.iter())
        .map(|(mut entry, (origin_crs, destination_crs))| {
            let live = entry
                .uid
                .as_deref()
                .and_then(|uid| live_by_uid.get(uid).copied());
            let schedule_route = ScheduleRouteEndpoints {
                origin_name: name_of(origin_crs),
                origin_crs: origin_crs.clone(),
                destination_name: name_of(destination_crs),
                destination_crs: destination_crs.clone(),
            };
            let membership = membership_json(&mut entry);
            let mode = entry_service_mode(&entry, &service_modes);
            let uid = raw_json_or_null(entry.uid_json)?;
            let calling_points = raw_json_or_null(entry.calling_points_json)?;
            Ok(line_train_json(
                uid,
                calling_points,
                live,
                &schedule_route,
                membership,
                mode,
            ))
        })
        .collect::<Result<Vec<_>, (StatusCode, String)>>()?;

    Ok(with_scope_applied(
        Json(result),
        scopes.is_some().then_some(has_scope),
    ))
}

/// `/trains?view=summary` (2026-10-06): the line page's slim, windowed
/// view -- see [`super::line_trains_summary`]. `scope` defaults to
/// `line,shared` here.
async fn get_line_trains_summary(
    app: &App,
    id: &str,
    service_date: chrono::NaiveDate,
    scopes: Option<Vec<String>>,
    query: &LineTrainsQuery,
) -> Result<axum::response::Response, (StatusCode, String)> {
    use super::line_trains_summary as summary;
    let params = summary::SummaryParams {
        window: summary::parse_window(query.from.as_deref(), query.to.as_deref())
            .map_err(summary::bad_request)?,
        directions: summary::parse_directions(query.direction.as_deref())
            .map_err(summary::bad_request)?,
        at: query
            .at
            .as_deref()
            .filter(|s| !s.trim().is_empty())
            .map(|s| summary::parse_minute("at", s))
            .transpose()
            .map_err(summary::bad_request)?,
        limit: summary::parse_limit(query.limit.as_deref()).map_err(summary::bad_request)?,
    };
    let scopes = scopes.unwrap_or_else(|| vec!["line".to_string(), "shared".to_string()]);
    summary::build(app, id, service_date, scopes, &params)
        .await
        .map_err(internal_error)?
        .ok_or_else(|| no_population(id, service_date))
}

/// `GET /public/lines/{id}/timetable` (2026-10-07): the line's full-day
/// timetable, cursor-paged -- see [`super::line_timetable`]. Same date
/// default, read gate and 404 as `/trains`.
async fn get_line_timetable(
    State(app): State<App>,
    Path(id): Path<String>,
    Query(query): Query<super::line_timetable::TimetableQuery>,
    OptionalAuthenticatedUser(user): OptionalAuthenticatedUser,
) -> Result<axum::response::Response, (StatusCode, String)> {
    let service_date = resolve_schedule_date(query.date, super::london_today());
    if !readable_line_id(&app, &id, &user).await? {
        return Err(no_population(&id, service_date));
    }
    let scopes = parse_scope(query.scope.as_deref()).map_err(|e| (StatusCode::BAD_REQUEST, e))?;
    let params = super::line_timetable::parse_params(&query, scopes)
        .map_err(super::line_trains_summary::bad_request)?;
    super::line_timetable::build(&app, &id, service_date, params)
        .await
        .map_err(internal_error)?
        .ok_or_else(|| no_population(&id, service_date))
}

/// A `/trains` entry's membership fields, moved out of its row.
fn membership_json(entry: &mut queries::LineTrainEntryRow) -> LineMembershipJson {
    LineMembershipJson {
        scope: entry.scope.take(),
        direction: entry.direction.take(),
        run_first_crs: entry.run_first_crs.take(),
        run_last_crs: entry.run_last_crs.take(),
        line_due: entry.line_due_time.take().map(|time| LineDueJson {
            time,
            day_offset: entry.line_due_day_offset.unwrap_or(0),
        }),
    }
}

/// `body` as a response, with [`SCOPE_APPLIED_HEADER`] when a scope filter
/// was requested (`applied` is `Some`).
pub(crate) fn with_scope_applied(
    body: impl axum::response::IntoResponse,
    applied: Option<bool>,
) -> axum::response::Response {
    let mut response = body.into_response();
    if let Some(applied) = applied {
        response.headers_mut().insert(
            SCOPE_APPLIED_HEADER,
            axum::http::HeaderValue::from_static(if applied { "true" } else { "false" }),
        );
    }
    response
}

/// A line-population entry's service mode: `schedule_services` first (it
/// knows the category, so a permanent bus and a replacement bus differ),
/// else the population's own Train Status.
fn entry_service_mode(
    entry: &queries::LineTrainEntryRow,
    modes: &HashMap<String, crate::data::schedule_services::ServiceMode>,
) -> crate::data::schedule_services::ServiceMode {
    entry
        .uid
        .as_deref()
        .and_then(|uid| modes.get(uid).copied())
        .unwrap_or_else(|| {
            crate::data::schedule_services::ServiceMode::from_train_status(
                entry
                    .train_status
                    .as_deref()
                    .and_then(|status| status.chars().next()),
            )
        })
}

async fn get_line_definition(
    State(app): State<App>,
    Path(id): Path<String>,
    OptionalAuthenticatedUser(user): OptionalAuthenticatedUser,
) -> Result<Json<LineDefinitionSummary>, (StatusCode, String)> {
    if let Some(catalogue_line) = app.config.lines.iter().find(|l| l.id == id) {
        return Ok(Json(LineDefinitionSummary {
            stations: catalogue_line
                .stations
                .iter()
                .map(|s| s.crs.clone())
                .collect(),
            operators: catalogue_line.operators.clone(),
        }));
    }

    // Custom lines are private (see get_line, Task 4) -- this endpoint uses
    // `OptionalAuthenticatedUser` rather than `AuthenticatedUser`, since
    // (unlike get_line) a catalogue id is a completely valid, sessionless
    // request above; a custom id, though, still only ever resolves for its
    // real owner -- doesn't exist, exists but owned by someone else, exists
    // but is a legacy NULL-owner row, and "no session at all" all collapse
    // to the same 404, reusing this route's own existing not-found message.
    // Never 403 -- see this crate's Global Constraints.
    let custom = custom_lines::get_custom_line(&app.database, &id)
        .await
        .map_err(internal_error)?;
    let Some((custom, owner)) = custom else {
        return Err((StatusCode::NOT_FOUND, "line not found".to_string()));
    };
    let caller_owns_it = matches!((&user, &owner), (Some(u), Some(o)) if &u.id == o);
    // ...or the caller is a member of a group the owner granted this line
    // into (custom-line group sharing, design §3.2): one more disjunct on
    // the ownership gate, same 404 and same message for everyone outside
    // both sets. An anonymous caller has no `user_id` to bind and so falls
    // straight through to the 404 with no extra query, exactly as before.
    let caller_may_read = caller_owns_it
        || match &user {
            Some(u) => custom_lines::readable_custom_line_ids(
                &app.database,
                std::slice::from_ref(&id),
                &u.id,
            )
            .await
            .map_err(internal_error)?
            .contains(&id),
            None => false,
        };
    if !caller_may_read {
        return Err((StatusCode::NOT_FOUND, "line not found".to_string()));
    }

    Ok(Json(LineDefinitionSummary {
        stations: custom.stations,
        operators: custom.operators,
    }))
}

/// `Cache-Control` for `GET /lines` when the caller is anonymous --
/// same rationale/value as `routes::stanox_crs::STANOX_CRS_CACHE_CONTROL`
/// (see that constant's doc comment): the catalogue+TfL portion of this
/// route's output is a slow-changing whole-table dump served with no cache
/// header at all (finding "Whole-table dumps served uncached to anonymous
/// callers"). Only used for the anonymous branch -- see
/// [`LINES_PRIVATE_CACHE_CONTROL`] for why an authenticated response must
/// never share this value.
const LINES_PUBLIC_CACHE_CONTROL: &str = "public, max-age=3600";

/// `Cache-Control` for `GET /lines` when the caller IS authenticated. Unlike
/// `stanox_crs`/`island_of_ireland`'s catalogue dumps, this route's body
/// varies per caller once logged in -- it splices in the caller's own
/// private custom lines (see the `if let Some(user)` block below) -- so a
/// shared/public cache header here would risk one user's browser or an
/// intermediary cache serving another user's private custom-line list back
/// to them. `private, no-store` + `Vary: Cookie` mirrors
/// `routes::incidents::get_incident`'s existing precedent for the same
/// "session-dependent body on an otherwise-public-looking path" shape (see
/// that route's own doc comment).
const LINES_PRIVATE_CACHE_CONTROL: &str = "private, no-store";

async fn list_lines(
    State(app): State<App>,
    OptionalAuthenticatedUser(user): OptionalAuthenticatedUser,
) -> Result<
    (
        [(axum::http::header::HeaderName, &'static str); 2],
        Json<Vec<LineSummary>>,
    ),
    (StatusCode, String),
> {
    let mut out: Vec<LineSummary> = app
        .config
        .lines
        .iter()
        .map(|l| LineSummary {
            id: l.id.clone(),
            name: l.name.clone(),
            category: l.category.clone(),
            operators: l.operators.clone(),
            source: "catalogue",
        })
        .collect();

    // Custom lines are now private (see get_line, Task 4) -- an
    // authenticated caller sees only their own; an anonymous visitor sees
    // none at all, same shape as today's default but now also true for a
    // logged-in non-owner. Catalogue and TfL entries here are completely
    // unaffected -- no filtering, no auth requirement change.
    //
    // Deliberately NOT widened by custom-line group sharing (design §3.2),
    // unlike the four read gates that were: this list is "what can I
    // create/edit" -- it backs the All Lines table's own-lines rows, the
    // edit-picker flows, and the group share picker -- not "what am I
    // allowed to view". A line granted to the caller through a group
    // appears on that group's page, on the home page's "Lines shared with
    // you" section, and at /lines/{id}; listing it HERE would blur "mine
    // to edit" with "visible to me via a group" and would also offer the
    // caller a line they don't own in the share picker, which
    // `groups::grant_custom_line` would then refuse.
    if let Some(user) = &user {
        let custom = custom_lines::list_custom_lines_for_user(&app.database, &user.id)
            .await
            .map_err(internal_error)?;
        out.extend(custom.into_iter().map(|c| LineSummary {
            id: c.id,
            name: c.name,
            category: "custom".to_string(),
            operators: c.operators,
            source: "custom",
        }));
    }

    // TfL lines, from the rows crates/poller-tfl wrote — see
    // `queries::tfl_line_summaries` for why they are not catalogue TOML
    // files. `category` carries the TfL mode name (`tube`, `dlr`,
    // `overground`, `elizabeth-line`, `tram`), which is the honest answer
    // to "what kind of line is this" for a network with no `main-line` /
    // `commuter` / `regional` distinction, and is what the line detail
    // page renders as "Category:".
    let tfl = queries::tfl_line_summaries(&app.database)
        .await
        .map_err(internal_error)?;
    out.extend(
        tfl.into_iter()
            .filter(|line| !is_merged_into_nr_line(&line.id))
            .map(|line| LineSummary {
                id: line.id,
                name: tfl_display_name(&line.name),
                category: line.mode_name,
                operators: vec![common::TFL_OPERATOR.to_string()],
                source: "tfl",
            }),
    );

    let cache_control = if user.is_some() {
        LINES_PRIVATE_CACHE_CONTROL
    } else {
        LINES_PUBLIC_CACHE_CONTROL
    };
    Ok((
        [
            (axum::http::header::CACHE_CONTROL, cache_control),
            (axum::http::header::VARY, "Cookie"),
        ],
        Json(out),
    ))
}

/// Whether a `TfL` line's summary should be omitted from `/public/lines`
/// because an NR/Darwin-sourced line already covers the same railway and is
/// shown in its place, carrying this `TfL` line's status as a secondary field
/// on its detail view instead (`crates/api/src/routes/line_status.rs::get_line_status`).
/// See `docs/superpowers/specs/2026-08-22-tfl-service-metrics-v2-design.md`
/// Area 1.
fn is_merged_into_nr_line(tfl_line_id: &str) -> bool {
    common::nr_line_id_for_tfl(tfl_line_id).is_some()
}

/// Suffixes a `TfL` line's raw name for the `/public/lines` list, so it's
/// distinguishable from any same-named National Rail catalogue line (e.g.
/// `lines/northern.toml`'s "Northern" vs `TfL`'s own "Northern" line, or
/// `lines/elizabeth-line.toml`'s "Elizabeth line" vs `TfL`'s "Elizabeth
/// line"). The All Lines table has no Category/Operators column, so two
/// identical-looking rows would otherwise be indistinguishable without
/// filtering by operator.
fn tfl_display_name(name: &str) -> String {
    format!("{name} (TfL)")
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct CreateLineRequest {
    name: String,
    operators: Vec<String>,
    stations: Vec<String>,
    /// Still read so an old client's `[]` parses, but a non-empty list is a
    /// 400: see [`HEADCODE_PREFIXES_UNSUPPORTED`].
    #[serde(default)]
    headcode_prefixes: Vec<String>,
    #[serde(default)]
    destination_crs_filter: Vec<String>,
}

/// The 400 for a non-empty `headcode_prefixes`. The aggregator matches the
/// prefixes against each sampled departure's headcode, but poller-ldbws
/// reads the public `GetDepBoardWithDetails` board, which has no headcode,
/// so the filter can never match anything (ds-workers now ignores it for a
/// departure without a headcode). No production custom line set one when
/// this was added (DS-804).
const HEADCODE_PREFIXES_UNSUPPORTED: &str = "Headcode prefixes aren't supported, because live \
     departure data doesn't include headcodes. Leave the list empty.";

/// A real 3-letter station code, ASCII-alphabetic only, case-insensitive --
/// same check as `routes::trains::normalize_crs`/`journeys::is_three_letter_crs`/
/// `journey_templates::is_three_letter_crs` (each module keeps its own
/// private copy rather than reaching across the module boundary, matching
/// this codebase's existing convention for this exact check).
///
/// This is the gate for `CreateLineRequest::stations`: a custom line's
/// stations flow, completely unvalidated before this, straight into
/// `LineDefinition::sample_stations` (`From<CustomLine> for LineDefinition`)
/// and from there into `poller-ldbws`'s `fetch_departures_once`, which
/// splices each one directly into a `GetDepBoardWithDetails/{crs}` URL path
/// alongside the org's own RDM API key. Without this check, any
/// authenticated user could submit a station value containing `/`, `?`, or
/// other URL-structuring characters and redirect that request to an
/// arbitrary path/query on the RDM host, or simply submit a large number of
/// distinct bogus values to inflate per-cycle request volume against quota
/// (M3, 2026-09-26 review).
fn is_three_letter_crs(crs: &str) -> bool {
    let trimmed = crs.trim();
    trimmed.chars().count() == 3 && trimmed.chars().all(|c| c.is_ascii_alphabetic())
}

/// Rejects `stations` if any entry isn't a plausible CRS code (see
/// [`is_three_letter_crs`]), naming the first offender in the error message.
fn validate_station_crs_codes(stations: &[String]) -> Result<(), (StatusCode, String)> {
    if let Some(bad) = stations.iter().find(|s| !is_three_letter_crs(s)) {
        return Err((
            StatusCode::BAD_REQUEST,
            format!("'{bad}' is not a valid 3-letter station code"),
        ));
    }
    Ok(())
}

/// Trims, uppercases and dedupes `stations` and `destination_crs_filter`
/// before validation, so the "at least 2 stations" rule counts distinct
/// stations (`["WOK", " wok"]` is one station, not two) -- see
/// [`custom_lines::normalize_crs_list`]. The data layer normalises again
/// on write; doing it here too keeps the checks and the stored row in
/// agreement.
fn normalize_line_request(req: &mut CreateLineRequest) {
    req.stations = custom_lines::normalize_crs_list(&req.stations);
    req.destination_crs_filter = custom_lines::normalize_crs_list(&req.destination_crs_filter);
}

/// The entries of `stations` missing from the `stations` reference table
/// (empty while that table is unpopulated -- see
/// [`custom_lines::unknown_station_codes`]).
async fn unknown_stations(
    app: &App,
    stations: &[String],
) -> Result<Vec<String>, (StatusCode, String)> {
    custom_lines::unknown_station_codes(&app.database, stations)
        .await
        .map_err(internal_error)
}

/// 400s naming the first of `unknown` (from [`unknown_stations`]) that
/// isn't in `allowed`.
///
/// Every station of a custom line becomes a recurring `poller-ldbws`
/// request against the org's RDM quota, so a well-formed but made-up code
/// such as `ZZZ` costs a request per cycle until LDBWS's invalid-CRS
/// response gets it pruned (and re-probed hourly). The `stations` table is
/// the RDM Knowledgebase station feed -- the same station set LDBWS serves
/// -- and the form's own station search reads it, so a code it doesn't
/// hold is a typo or invention rather than a real station LDBWS knows
/// about. One primary-key lookup per station, at most
/// [`MAX_CUSTOM_LINE_STATIONS`], on a rare write path.
fn reject_unknown_stations(
    unknown: &[String],
    allowed: &[String],
) -> Result<(), (StatusCode, String)> {
    if let Some(bad) = unknown.iter().find(|code| !allowed.contains(code)) {
        return Err((
            StatusCode::BAD_REQUEST,
            format!("'{bad}' is not a known station code"),
        ));
    }
    Ok(())
}

/// Most stations one custom line may list. The longest catalogue line
/// (thameslink-southern) has 61; every station is polled by `poller-ldbws`,
/// so this bounds recurring work as well as storage (API-7). 100 leaves
/// room above it (it was 200 before the DS-534 assessment).
const MAX_CUSTOM_LINE_STATIONS: usize = 100;
/// Most entries in each of `operators` and `destination_crs_filter`
/// (API-7).
const MAX_CUSTOM_LINE_LIST_ITEMS: usize = 32;

/// Every body check `create_line` and `update_line` share. Only
/// `stations` used to be validated; the other lists and the name went
/// into TEXT/TEXT[] columns verbatim (API-7).
fn validate_line_request(req: &CreateLineRequest) -> Result<(), (StatusCode, String)> {
    let bad_request = |msg: String| (StatusCode::BAD_REQUEST, msg);
    if req.name.trim().is_empty() {
        return Err(bad_request("name must not be empty".to_string()));
    }
    super::validate_short_text("The line name", &req.name, common::CUSTOM_NAME_MAX_LENGTH)
        .map_err(bad_request)?;
    if req.stations.len() < 2 {
        return Err(bad_request("a line needs at least 2 stations".to_string()));
    }
    if req.stations.len() > MAX_CUSTOM_LINE_STATIONS {
        return Err(bad_request(format!(
            "a line can have at most {MAX_CUSTOM_LINE_STATIONS} stations"
        )));
    }
    validate_station_crs_codes(&req.stations)?;
    // ATOC codes are two characters; three allows the `TFL` pseudo-code the
    // catalogue's own TfL lines carry.
    super::validate_code_list(
        "Operators",
        &req.operators,
        MAX_CUSTOM_LINE_LIST_ITEMS,
        "two-letter operator codes, like SW or GW",
        |v| super::is_ascii_code(v.trim(), 2, 3, false),
    )
    .map_err(bad_request)?;
    if !req.headcode_prefixes.is_empty() {
        return Err(bad_request(HEADCODE_PREFIXES_UNSUPPORTED.to_string()));
    }
    super::validate_code_list(
        "Destination stations",
        &req.destination_crs_filter,
        MAX_CUSTOM_LINE_LIST_ITEMS,
        "three-letter station codes, like WAT",
        |v| super::is_crs_code(v.trim()),
    )
    .map_err(bad_request)?;
    Ok(())
}

async fn create_line(
    State(app): State<App>,
    user: AuthenticatedUser,
    Json(mut req): Json<CreateLineRequest>,
) -> Result<Json<LineSummary>, (StatusCode, String)> {
    normalize_line_request(&mut req);
    validate_line_request(&req)?;
    reject_unknown_stations(&unknown_stations(&app, &req.stations).await?, &[])?;
    if custom_lines::slugify(&req.name) == "custom-" {
        return Err((
            StatusCode::BAD_REQUEST,
            "name must contain at least one letter or digit".to_string(),
        ));
    }

    // Per-user cap. Every custom line is reloaded and fully re-evaluated by
    // `aggregator`'s cycle (matcher, segment rebuild, status/stats writes)
    // every 60 seconds for as long as it exists, so unbounded creation is
    // unbounded recurring work for the whole system, not just this user's own
    // storage -- see `custom_lines::MAX_CUSTOM_LINES_PER_USER`.
    //
    // This count is the early refusal. The one that holds under concurrent
    // creates is `insert_custom_line_capped`'s, in the insert's transaction
    // under the user's quota lock; it answers the same 400 through
    // `internal_error`.
    let owned = custom_lines::count_custom_lines_for_user(&app.database, &user.id)
        .await
        .map_err(internal_error)?;
    if owned >= custom_lines::MAX_CUSTOM_LINES_PER_USER {
        return Err((
            StatusCode::BAD_REQUEST,
            crate::data::quota::Exceeded::CustomLines.message(),
        ));
    }

    let created = custom_lines::insert_custom_line_capped(
        &app.database,
        NewCustomLine {
            name: req.name,
            operators: req.operators,
            stations: req.stations,
            headcode_prefixes: req.headcode_prefixes,
            destination_crs_filter: req.destination_crs_filter,
        },
        &user.id,
    )
    .await
    .map_err(internal_error)?;

    Ok(Json(LineSummary {
        id: created.id,
        name: created.name,
        category: "custom".to_string(),
        operators: created.operators,
        source: "custom",
    }))
}

async fn get_line(
    State(app): State<App>,
    Path(id): Path<String>,
    user: AuthenticatedUser,
) -> Result<Json<CustomLineDetail>, (StatusCode, String)> {
    let line = custom_lines::get_custom_line(&app.database, &id)
        .await
        .map_err(internal_error)?;

    // Doesn't exist, exists with no owner at all (legacy NULL row), and
    // exists but owned by someone else are all treated identically -- the
    // same 404, same message update_line/delete_line already use for
    // "exists but not yours" -- so an external observer gets no signal
    // distinguishing any of the three cases. No session at all never
    // reaches this line: AuthenticatedUser's own extractor already
    // rejected with 401 before this handler runs. (No separate
    // catalogue-id check needed either, same as before this task:
    // `get_custom_line` only ever queries the `custom_lines` table, so a
    // catalogue id naturally comes back `None` here too.)
    let Some((line, owner)) = line else {
        return Err((StatusCode::NOT_FOUND, "custom line not found".to_string()));
    };
    let is_owner = owner.as_deref() == Some(user.id.as_str());
    if !is_owner {
        // Not the owner -- but they may still be a member of a group the
        // owner granted this line into (custom-line group sharing, design
        // §3.2). One more disjunct on the existing ownership gate; anyone
        // outside BOTH sets still gets the identical 404 and the identical
        // message a total stranger gets, so "doesn't exist" and "exists,
        // not shared with you" stay indistinguishable. Never 403.
        let readable = custom_lines::readable_custom_line_ids(
            &app.database,
            std::slice::from_ref(&id),
            &user.id,
        )
        .await
        .map_err(internal_error)?;
        if !readable.contains(&id) {
            return Err((StatusCode::NOT_FOUND, "custom line not found".to_string()));
        }
    }

    // Owner-only. Guarded twice on purpose: this branch, and
    // `groups_shared_with_line`'s own `EXISTS (... cl.user_id = $2)` --
    // see that function's doc comment and `CustomLineDetail`'s.
    let shared_with_groups = if is_owner {
        crate::data::groups::groups_shared_with_line(&app.database, &id, &user.id)
            .await
            .map_err(internal_error)?
    } else {
        Vec::new()
    };

    Ok(Json(CustomLineDetail {
        id: line.id,
        name: line.name,
        operators: line.operators,
        stations: line.stations,
        headcode_prefixes: line.headcode_prefixes,
        destination_crs_filter: line.destination_crs_filter,
        is_owner,
        shared_with_groups,
    }))
}

async fn update_line(
    State(app): State<App>,
    Path(id): Path<String>,
    user: AuthenticatedUser,
    Json(mut req): Json<CreateLineRequest>,
) -> Result<Json<LineSummary>, (StatusCode, String)> {
    if app.config.lines.iter().any(|l| l.id == id) {
        return Err((
            StatusCode::BAD_REQUEST,
            "cannot edit a catalogue line".to_string(),
        ));
    }
    normalize_line_request(&mut req);
    validate_line_request(&req)?;
    // A station already on this line stays allowed even if it has since
    // left the reference table (a closure, a feed hiccup), so an unrelated
    // edit such as a rename never fails over it. Read only when something
    // is unknown, which is the rare path. A line the caller doesn't own
    // reads as having no stations here and still gets its 404 below.
    let unknown = unknown_stations(&app, &req.stations).await?;
    if !unknown.is_empty() {
        let existing = custom_lines::get_custom_line(&app.database, &id)
            .await
            .map_err(internal_error)?
            .filter(|(_, owner)| owner.as_deref() == Some(user.id.as_str()))
            .map(|(line, _)| custom_lines::normalize_crs_list(&line.stations))
            .unwrap_or_default();
        reject_unknown_stations(&unknown, &existing)?;
    }
    // Deliberately no `slugify(&req.name) == "custom-"` check here, unlike
    // `create_line`: that check exists solely to guard id derivation from
    // an all-punctuation name, and `update_line` never derives an id (see
    // [`custom_lines::update_custom_line`]) — an edit that renames a line
    // to something like "!!!" is harmless here.

    let updated = custom_lines::update_custom_line(
        &app.database,
        &id,
        NewCustomLine {
            name: req.name,
            operators: req.operators,
            stations: req.stations,
            headcode_prefixes: req.headcode_prefixes,
            destination_crs_filter: req.destination_crs_filter,
        },
        &user.id,
    )
    .await
    .map_err(internal_error)?;

    let Some(updated) = updated else {
        return Err((StatusCode::NOT_FOUND, "custom line not found".to_string()));
    };

    Ok(Json(LineSummary {
        id: updated.id,
        name: updated.name,
        category: "custom".to_string(),
        operators: updated.operators,
        source: "custom",
    }))
}

async fn delete_line(
    State(app): State<App>,
    Path(id): Path<String>,
    user: AuthenticatedUser,
) -> Result<StatusCode, (StatusCode, String)> {
    if app.config.lines.iter().any(|l| l.id == id) {
        return Err((
            StatusCode::BAD_REQUEST,
            "cannot delete a catalogue line".to_string(),
        ));
    }

    let deleted = custom_lines::delete_custom_line(&app.database, &id, &user.id)
        .await
        .map_err(internal_error)?;
    if !deleted {
        return Err((StatusCode::NOT_FOUND, "custom line not found".to_string()));
    }

    Ok(StatusCode::NO_CONTENT)
}

#[expect(
    clippy::needless_pass_by_value,
    reason = "used as a map_err callback, which passes the error by value"
)]
fn internal_error(err: anyhow::Error) -> (StatusCode, String) {
    if let Some(unavailable) = crate::unavailable::response_for(&err) {
        return unavailable;
    }
    if let Some(exceeded) = crate::data::quota::response_for(&err) {
        return exceeded;
    }
    tracing::error!(error = ?err, "custom line operation failed");
    (
        StatusCode::INTERNAL_SERVER_ERROR,
        "operation failed".to_string(),
    )
}

#[cfg(test)]
mod custom_line_detail_wire_shape_tests {
    use super::*;

    /// Pins `CustomLineDetail`'s exact JSON key set, the same way
    /// `data::groups`'s `group_train_wire_shape_tests` pins `GroupTrain`'s.
    /// This is the most privacy-sensitive shape this file serves: since
    /// custom-line group sharing it reaches a NON-owner (a fellow group
    /// member) in full, so a field added here by accident is disclosed to
    /// everyone in every group the line is shared into. `isOwner` and
    /// `sharedWithGroups` are load-bearing and must not be dropped either
    /// -- the frontend's Edit/Delete gate reads the first.
    #[test]
    fn custom_line_detail_json_keys_are_exactly_the_definition_plus_the_two_sharing_fields() {
        let value = serde_json::to_value(CustomLineDetail {
            id: "custom-my-commute".to_string(),
            name: "My Commute".to_string(),
            operators: vec!["SW".to_string()],
            stations: vec!["WOK".to_string(), "CLJ".to_string()],
            headcode_prefixes: vec![],
            destination_crs_filter: vec![],
            is_owner: true,
            shared_with_groups: vec![],
        })
        .expect("serialize");
        let mut keys: Vec<&str> = value
            .as_object()
            .expect("object")
            .keys()
            .map(String::as_str)
            .collect();
        keys.sort_unstable();
        assert_eq!(
            keys,
            vec![
                "destinationCrsFilter",
                "headcodePrefixes",
                "id",
                "isOwner",
                "name",
                "operators",
                "sharedWithGroups",
                "stations",
            ]
        );
    }

    /// `LineGroupRef` carries a group's id and display name and nothing
    /// else -- never a member list, a role, a member count, or the
    /// grant's own timestamp.
    #[test]
    fn line_group_ref_json_carries_only_an_id_and_a_name() {
        let value = serde_json::to_value(crate::data::groups::LineGroupRef {
            id: "grp-1".to_string(),
            name: "Family".to_string(),
        })
        .expect("serialize");
        let mut keys: Vec<&str> = value
            .as_object()
            .expect("object")
            .keys()
            .map(String::as_str)
            .collect();
        keys.sort_unstable();
        assert_eq!(keys, vec!["id", "name"]);
    }
}

#[cfg(test)]
#[expect(
    clippy::items_after_statements,
    reason = "test code: fixtures sit next to their use"
)]
mod tests {
    use super::*;

    fn bus_row() -> queries::LineTrainEntryRow {
        queries::LineTrainEntryRow {
            uid_json: Some("\"C30818\"".to_owned()),
            uid: Some("C30818".to_owned()),
            calling_points_json: Some("[]".to_owned()),
            train_status: Some("B".to_owned()),
            first_tiploc: None,
            last_tiploc: None,
            scope: Some("shared".to_owned()),
            direction: Some("up".to_owned()),
            run_first_crs: Some("WEY".to_owned()),
            run_last_crs: Some("WAT".to_owned()),
            line_due_time: Some("06:10:00".to_owned()),
            line_due_day_offset: Some(0),
        }
    }

    /// The handler takes the membership fields out of the row first; the
    /// service mode (`uid`, `train_status`) must still be read correctly.
    #[test]
    fn a_line_entry_yields_both_membership_and_service_mode() {
        use crate::data::schedule_services::ServiceMode;
        let mut entry = bus_row();
        let membership = membership_json(&mut entry);
        assert_eq!(membership.scope.as_deref(), Some("shared"));
        assert_eq!(
            membership.line_due.map(|due| due.time).as_deref(),
            Some("06:10:00")
        );
        // No schedule_services row: the population's Train Status decides.
        assert_eq!(
            entry_service_mode(&entry, &HashMap::new()),
            ServiceMode::Bus
        );
        // A schedule_services row wins.
        let modes = HashMap::from([("C30818".to_owned(), ServiceMode::ReplacementBus)]);
        assert_eq!(
            entry_service_mode(&entry, &modes),
            ServiceMode::ReplacementBus
        );
    }

    #[test]
    fn tfl_names_are_suffixed_to_disambiguate_from_catalogue_lines() {
        // `lines/northern.toml` and `lines/elizabeth-line.toml` share these
        // exact names with their TfL counterparts; the suffix is what lets
        // a user tell them apart on `/lines`, which has no Category or
        // Operators column.
        assert_eq!(tfl_display_name("Northern"), "Northern (TfL)");
        assert_eq!(tfl_display_name("Elizabeth line"), "Elizabeth line (TfL)");
    }

    #[test]
    fn catalogue_and_custom_line_summaries_are_not_suffixed() {
        // Catalogue/custom `LineSummary`s are built directly from their
        // source `name` with no transformation — only the TfL branch of
        // `list_lines` routes through `tfl_display_name`.
        let catalogue = LineSummary {
            id: "northern".to_string(),
            name: "Northern".to_string(),
            category: "main-line".to_string(),
            operators: vec!["NT".to_string()],
            source: "catalogue",
        };
        assert_eq!(catalogue.name, "Northern");
    }

    #[test]
    fn a_tfl_line_with_an_nr_counterpart_is_suppressed() {
        assert!(is_merged_into_nr_line("tfl-elizabeth"));
    }

    #[test]
    fn an_overground_tfl_line_with_an_nr_counterpart_is_suppressed() {
        // Area 2 -- see docs/superpowers/specs/2026-08-22-tfl-service-metrics-v2-design.md.
        assert!(is_merged_into_nr_line("tfl-mildmay"));
    }

    #[test]
    fn a_tfl_line_with_no_nr_counterpart_is_not_suppressed() {
        assert!(!is_merged_into_nr_line("tfl-northern"));
    }

    #[test]
    fn resolve_schedule_date_uses_the_explicit_date_when_given() {
        let today = chrono::NaiveDate::from_ymd_opt(2026, 9, 5).unwrap();
        let requested = chrono::NaiveDate::from_ymd_opt(2026, 9, 1).unwrap();
        assert_eq!(resolve_schedule_date(Some(requested), today), requested);
    }

    #[test]
    fn resolve_schedule_date_defaults_to_today_when_absent() {
        let today = chrono::NaiveDate::from_ymd_opt(2026, 9, 5).unwrap();
        assert_eq!(resolve_schedule_date(None, today), today);
    }

    #[test]
    fn is_three_letter_crs_accepts_a_real_code_in_either_case() {
        assert!(is_three_letter_crs("WOK"));
        assert!(is_three_letter_crs("wok"));
        assert!(is_three_letter_crs(" WOK "));
    }

    #[test]
    fn is_three_letter_crs_rejects_wrong_length() {
        assert!(!is_three_letter_crs("WO"));
        assert!(!is_three_letter_crs("WOKE"));
        assert!(!is_three_letter_crs(""));
    }

    #[test]
    fn is_three_letter_crs_rejects_non_alphabetic_characters() {
        // The exact shape M3 (2026-09-26 review) is guarding against: a
        // value with URL-structuring characters that would otherwise flow
        // straight into `poller-ldbws`'s `GetDepBoardWithDetails/{crs}` path.
        assert!(!is_three_letter_crs("W1K"));
        assert!(!is_three_letter_crs("W/K"));
        assert!(!is_three_letter_crs("W?K"));
    }

    fn line_request() -> CreateLineRequest {
        CreateLineRequest {
            name: "My Commute".to_string(),
            operators: vec!["SW".to_string()],
            stations: vec!["WOK".to_string(), "WAT".to_string()],
            headcode_prefixes: vec![],
            destination_crs_filter: vec!["WAT".to_string()],
        }
    }

    #[test]
    fn validate_line_request_accepts_a_well_formed_line() {
        assert!(validate_line_request(&line_request()).is_ok());
    }

    #[test]
    fn validate_line_request_bounds_every_text_field() {
        let huge = "x".repeat(2 * 1024 * 1024);
        type Mutation = Box<dyn Fn(&mut CreateLineRequest)>;
        let cases: Vec<(&str, Mutation)> = vec![
            ("long name", Box::new(|r| r.name = "n".repeat(101))),
            (
                "operator name",
                Box::new(|r| r.operators = vec!["South Western".to_string()]),
            ),
            ("huge operator", {
                let huge = huge.clone();
                Box::new(move |r| r.operators = vec![huge.clone()])
            }),
            (
                "too many operators",
                Box::new(|r| r.operators = vec!["SW".to_string(); 33]),
            ),
            ("huge headcode", {
                let huge = huge.clone();
                Box::new(move |r| r.headcode_prefixes = vec![huge.clone()])
            }),
            (
                "bad destination",
                Box::new(|r| r.destination_crs_filter = vec!["Waterloo".to_string()]),
            ),
            (
                "too many stations",
                Box::new(|r| r.stations = vec!["WAT".to_string(); 201]),
            ),
        ];
        for (what, mutate) in cases {
            let mut req = line_request();
            mutate(&mut req);
            let err = validate_line_request(&req).expect_err(what);
            assert_eq!(err.0, StatusCode::BAD_REQUEST, "{what}");
            assert!(
                err.1.len() < 200,
                "{what}: the error must not echo the input: {}",
                err.1.len()
            );
        }
    }

    #[test]
    fn validate_line_request_rejects_any_headcode_prefix() {
        let mut req = line_request();
        req.headcode_prefixes = vec!["1P".to_string()];
        let err = validate_line_request(&req).expect_err("a headcode prefix");
        assert_eq!(
            err,
            (
                StatusCode::BAD_REQUEST,
                HEADCODE_PREFIXES_UNSUPPORTED.to_string()
            )
        );
    }

    /// `n` distinct well-formed codes (`AAA`, `AAB`, ...).
    fn distinct_codes(n: u8) -> Vec<String> {
        (0..n)
            .map(|i| {
                format!(
                    "A{}{}",
                    char::from(b'A' + i / 26),
                    char::from(b'A' + i % 26)
                )
            })
            .collect()
    }

    #[test]
    fn a_line_may_list_up_to_the_station_cap_and_no_more() {
        let mut req = line_request();
        req.stations = distinct_codes(100);
        assert!(validate_line_request(&req).is_ok());
        req.stations = distinct_codes(101);
        let err = validate_line_request(&req).expect_err("101 stations");
        assert_eq!(err.0, StatusCode::BAD_REQUEST);
    }

    /// Repeated codes are folded into one before the count, so a body of
    /// repeats can neither pass the minimum nor swell the stored line.
    #[test]
    fn repeated_station_codes_collapse_before_validation() {
        let mut req = line_request();
        req.stations = ["WOK", "wok", " WOK ", "WOK"].map(String::from).to_vec();
        normalize_line_request(&mut req);
        assert_eq!(req.stations, ["WOK"]);
        assert!(
            validate_line_request(&req).is_err(),
            "one station is too few"
        );

        req.stations = [distinct_codes(100), distinct_codes(100)].concat();
        normalize_line_request(&mut req);
        assert_eq!(req.stations.len(), 100);
        assert!(validate_line_request(&req).is_ok());
    }

    #[test]
    fn validate_station_crs_codes_accepts_genuine_codes() {
        assert!(validate_station_crs_codes(&["WOK".to_string(), "CLJ".to_string()]).is_ok());
    }

    #[test]
    fn validate_station_crs_codes_rejects_a_malformed_entry_naming_it_in_the_message() {
        let err = validate_station_crs_codes(&["WOK".to_string(), "../evil".to_string()])
            .expect_err("malformed station should be rejected");
        assert_eq!(err.0, StatusCode::BAD_REQUEST);
        assert!(err.1.contains("../evil"), "message was: {}", err.1);
    }
}

/// HTTP-layer tests for `get_line`, now that it's gated by
/// `AuthenticatedUser` and its ownership check is folded into the handler
/// itself (no more standalone pure `is_owner()` to unit-test — see this
/// task's brief). There's no earlier precedent in this crate for testing
/// an `AuthenticatedUser`-gated *read* route through the real
/// `axum::Router` (only pure `#[cfg(test)]` unit tests, and `#[ignore]`d
/// DB-layer tests that call query functions directly — see
/// `data::custom_lines::db_tests`, `data::users::db_tests`; the one prior
/// mention of `tower::ServiceExt::oneshot` in this crate,
/// `routes::line_status`'s module doc comment, was a throwaway compile
/// probe that was never kept). This module establishes that shape for
/// later tasks in the same plan to copy:
///
/// - `test_app` builds a real `App` (`Arc<AppState>`) by hand, exactly as
///   `AppState::init()` does but skipping `clap` and any live SSO
///   connection — every field is a plain, directly-constructible value
///   except `database`, which is the one field that has to be a real,
///   already-connected `PgPool` (`oidc` is never touched by `get_line`, so
///   it is an inert placeholder; see `auth::oidc::OidcClient::new`'s doc
///   comment for why it performs no network call).
/// - `test_router` mounts this crate's *actual* `routes::public_router()`
///   under `/public`, the same nesting `main.rs` uses, then calls
///   `.with_state(app)` to turn it into a `Service` a test can drive
///   directly with `tower::ServiceExt::oneshot` — no test-only routing,
///   so a passing test exercises the real extractor chain and the real
///   route table.
/// - `seed_session` inserts a real, resolvable session exactly the way a
///   successful `/auth/callback` would: a `users` row, then a `sessions`
///   row via `data::users::insert_session` keyed by
///   `auth::hash_session_token(raw_token)` — returning the *raw* token,
///   since that (not the hash) is what a real cookie carries and what
///   `AuthenticatedUser`'s extractor expects to hash on the way in.
///
/// A future test in this same shape (Tasks 5/6/7/8) can copy `test_app`/
/// `test_router`/`seed_session` near-verbatim; they're kept local to this
/// file rather than factored into a shared test-helper module since this
/// is the first and, so far, only file that needs them — promote them
/// only once a second file actually duplicates this setup.
#[cfg(test)]
#[expect(
    clippy::items_after_statements,
    clippy::too_many_lines,
    reason = "test code: fixtures sit next to their use; scenario tests read top to bottom"
)]
mod db_tests {
    use axum::body::Body;
    use axum::http::{Request, StatusCode, header};
    use serde_json::{Value, json};
    use sqlx::PgPool;
    use std::collections::HashMap;
    use tower::ServiceExt;

    use super::{
        LINES_PRIVATE_CACHE_CONTROL, LINES_PUBLIC_CACHE_CONTROL, SCOPE_APPLIED_HEADER, parse_scope,
    };
    use crate::app::{App, AppState};
    use crate::auth::hash_session_token;
    use crate::auth::oidc::{OidcClient, OidcConfig};
    use crate::data::config::{LineCatalogue, ServiceArguments};
    use crate::data::custom_lines::{self, NewCustomLine};
    use crate::data::queries;
    use crate::data::users::insert_session;

    /// Every `ServiceArguments` field filled with an inert placeholder
    /// except `lines`, which the caller supplies -- the one field a
    /// catalogue-id test actually needs to vary.
    fn test_app(pool: PgPool, lines: Vec<common::LineDefinition>) -> App {
        let config = ServiceArguments {
            bind_url: "0.0.0.0:0".to_string(),
            database_url: String::new(),
            migration_database_url: None,
            internal_oauth_issuer_url: "https://example.invalid".to_string(),
            internal_oauth_client_id: "test-internal-oauth-client".to_string(),
            internal_oauth_group_mcp: "srv-ds-mcp".to_string(),
            transit_networks: Vec::new(),
            source_images_file: None,
            admin_group: String::new(),
            sso_issuer_url: "https://example.invalid".to_string(),
            sso_client_id: "test-client".to_string(),
            sso_client_secret: "test-secret".to_string(),
            sso_redirect_url: "https://example.invalid/callback".to_string(),
            sso_post_login_redirect_url: "https://example.invalid/".to_string(),
            session_ttl_days: 14,
            session_max_age_days: 90,
            session_extend_throttle_hours: 24,
            session_recent_login_minutes: 15,
            history_retention_days: 7,
            daily_stats_retention_days: 300,
            half_hourly_stats_retention_hours: 840,
            metrics_enabled: false,
            metrics_port: 9091,
            defaults_file: None,
            lines: LineCatalogue(lines),
            vapid_public_key: "test-vapid-public-key".to_string(),
            full_coverage_enabled_default: false,
            schedule_match_interval_secs: 300,
            reconciliation_sweep_interval_secs: 300,
            schedule_enrichment_grace_minutes: 30,
            backlog_match_sweep_interval_secs: 300,
            session_cleanup_interval_secs: 3600,
            background_loops: true,
            past_travel_retention_days: 548,
            regular_journey_retention_days: 0,
            stale_push_subscription_days: 365,
            inactive_account_retention_days: 0,
        };

        std::sync::Arc::new(AppState {
            // Built from the same catalogue the real `AppState::init`
            // builds it from, so a test never gets a matcher that
            // disagrees with its own `config.lines`.
            line_matcher: common::matcher::LineMatcher::new(&config.lines),
            config,
            database: pool,
            oidc: OidcClient::new(OidcConfig {
                issuer_url: "https://example.invalid".to_string(),
                client_id: "test-client".to_string(),
                client_secret: "test-secret".to_string(),
                redirect_url: "https://example.invalid/callback".to_string(),
            })
            .expect("construct placeholder oidc client"),
            internal_oauth_verifier: crate::auth::internal_oauth::ServiceTokenVerifier::new(
                "https://example.invalid".to_string(),
                "test-internal-oauth-client".to_string(),
            )
            .expect("construct placeholder internal-oauth verifier"),
            delegated: std::sync::Arc::default(),
            tfl_arrivals: std::sync::Arc::default(),
            personal_tokens: std::sync::Arc::default(),
            logout_everywhere: crate::auth::logout_everywhere::LogoutEverywhere::default(),
            confirm_lasting_access: false,
            no_trains: std::sync::Arc::default(),
            schedule_crs_line_index: HashMap::new(),
        })
    }

    /// The real `public_router()`, nested under `/public` exactly as
    /// `main.rs` does, turned into a `tower::Service` a test can drive
    /// with `.oneshot(..)`.
    fn test_router(app: App) -> axum::Router {
        crate::app::Router::new()
            .nest("/public", crate::routes::public_router())
            .with_state(app)
    }

    /// Seeds a real, resolvable session for `user_id` (creating the user
    /// if it doesn't already exist) and returns the *raw* token -- send it
    /// as `Cookie: distant_signal_session=<raw>`, never the hash `sessions`
    /// actually stores.
    async fn seed_session(pool: &PgPool, user_id: &str) -> String {
        sqlx::query("INSERT INTO users (id, name) VALUES ($1, $2) ON CONFLICT (id) DO NOTHING")
            .bind(user_id)
            .bind(user_id)
            .execute(pool)
            .await
            .expect("seed fixture user");

        let raw_token = format!("test-raw-session-token-for-{user_id}");
        insert_session(pool, &hash_session_token(&raw_token), user_id, 14)
            .await
            .expect("seed fixture session");
        raw_token
    }

    /// Deletes a fixture user and everything that cascades from it
    /// (`sessions`, owned `custom_lines`, `pinned_lines` -- see
    /// `crates/ds-store/migrations/20260828100000_add_ownership.sql`'s
    /// `ON DELETE CASCADE`s). Explicit rather than relied-on-implicitly,
    /// matching `data::custom_lines::db_tests`'s existing multi-step
    /// cleanup convention.
    async fn cleanup_user(pool: &PgPool, user_id: &str) {
        sqlx::query("DELETE FROM users WHERE id = $1")
            .bind(user_id)
            .execute(pool)
            .await
            .expect("cleanup fixture user");
    }

    async fn connect() -> PgPool {
        let database_url =
            std::env::var("DATABASE_URL").expect("DATABASE_URL must be set to run this test");
        sqlx::postgres::PgPoolOptions::new()
            .connect(&database_url)
            .await
            .expect("connect to postgres")
    }

    /// Inserts any of `codes` missing from `stations` and returns the ones
    /// it added, for [`remove_stations`] to delete again afterwards.
    ///
    /// `create_line`/`update_line` reject codes the `stations` table doesn't
    /// hold (once it holds anything at all), so a request naming real
    /// stations must find them there whatever else earlier tests left in
    /// the table. Only rows this call inserted are removed again, so a
    /// database carrying real reference data keeps it.
    async fn ensure_stations(codes: &[&str]) -> Vec<String> {
        let pool = connect().await;
        sqlx::query_scalar(
            "INSERT INTO stations (crs, name) SELECT c, 'Test fixture ' || c FROM unnest($1::text[]) c \
             ON CONFLICT (crs) DO NOTHING RETURNING TRIM(crs)",
        )
        .bind(codes)
        .fetch_all(&pool)
        .await
        .expect("seed fixture stations")
    }

    async fn remove_stations(added: &[String]) {
        if added.is_empty() {
            return;
        }
        let pool = connect().await;
        sqlx::query("DELETE FROM stations WHERE crs = ANY($1::text[]::bpchar[])")
            .bind(added)
            .execute(&pool)
            .await
            .expect("remove fixture stations");
    }

    /// Issues a `PUT` or `DELETE` against `/public/lines/{id}` -- the two
    /// owner-only mutation routes, which custom-line group sharing
    /// deliberately did NOT widen. Same `(status, JSON-or-plain-text body)`
    /// return shape as `get_line` below.
    async fn mutate(
        router: axum::Router,
        method: &str,
        id: &str,
        raw_token: Option<&str>,
        body: Option<Value>,
    ) -> (StatusCode, Value) {
        let mut builder = Request::builder()
            .method(method)
            .uri(format!("/public/lines/{id}"));
        if let Some(token) = raw_token {
            builder = builder.header(header::COOKIE, format!("distant_signal_session={token}"));
        }
        let request = match body {
            Some(value) => builder
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    serde_json::to_vec(&value).expect("serialize request body"),
                ))
                .expect("build request"),
            None => builder.body(Body::empty()).expect("build request"),
        };
        let response = router.oneshot(request).await.expect("oneshot request");
        let status = response.status();
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .expect("read body");
        let value = if bytes.is_empty() {
            Value::Null
        } else {
            serde_json::from_slice(&bytes).unwrap_or_else(|_| {
                Value::String(String::from_utf8(bytes.to_vec()).expect("body is valid utf8"))
            })
        };
        (status, value)
    }

    /// Issues `GET /public/lines/{id}`, optionally with a session cookie.
    async fn get_line(
        router: axum::Router,
        id: &str,
        raw_token: Option<&str>,
    ) -> (StatusCode, Value) {
        let mut builder = Request::builder().uri(format!("/public/lines/{id}"));
        if let Some(token) = raw_token {
            builder = builder.header(header::COOKIE, format!("distant_signal_session={token}"));
        }
        let request = builder.body(Body::empty()).expect("build request");
        let response = router.oneshot(request).await.expect("oneshot request");
        let status = response.status();
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .expect("read body");
        // 401/404 bodies are plain-text ((StatusCode, String) -- see
        // `internal_error` and `get_line`'s own error returns), not JSON;
        // wrap them as a JSON string so every case can share one return
        // shape and callers can still assert on the exact message.
        let value = serde_json::from_slice(&bytes).unwrap_or_else(|_| {
            Value::String(String::from_utf8(bytes.to_vec()).expect("body is valid utf8"))
        });
        (status, value)
    }

    /// Issues `POST /public/lines` with a minimally-valid create body (a
    /// name and the 2 stations `create_line` requires).
    async fn create_line_request(
        router: axum::Router,
        raw_token: &str,
        name: &str,
    ) -> (StatusCode, Value) {
        create_line_with_body(
            router,
            raw_token,
            serde_json::json!({
                "name": name,
                "operators": ["SW"],
                "stations": ["WAT", "SUR"],
            }),
            &["WAT", "SUR"],
        )
        .await
    }

    /// `POST /public/lines` with `body`, with `real_stations` present in
    /// the `stations` table for the duration of the request (see
    /// [`ensure_stations`]).
    async fn create_line_with_body(
        router: axum::Router,
        raw_token: &str,
        body: Value,
        real_stations: &[&str],
    ) -> (StatusCode, Value) {
        let added = ensure_stations(real_stations).await;
        let request = Request::builder()
            .method("POST")
            .uri("/public/lines")
            .header(
                header::COOKIE,
                format!("distant_signal_session={raw_token}"),
            )
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(
                serde_json::to_vec(&body).expect("serialize request body"),
            ))
            .expect("build request");
        let response = router.oneshot(request).await.expect("oneshot request");
        remove_stations(&added).await;
        let status = response.status();
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .expect("read body");
        let value = serde_json::from_slice(&bytes).unwrap_or_else(|_| {
            Value::String(String::from_utf8(bytes.to_vec()).expect("body is valid utf8"))
        });
        (status, value)
    }

    /// A code the test database's `stations` table must not hold -- not a
    /// real CRS (checked against production's station list, 2026-10-01).
    const FAKE_CRS: &str = "QXQ";

    async fn stored_codes(pool: &PgPool, id: &str) -> (Vec<String>, Vec<String>) {
        sqlx::query_as("SELECT stations, destination_crs_filter FROM custom_lines WHERE id = $1")
            .bind(id)
            .fetch_one(pool)
            .await
            .expect("read stored line")
    }

    async fn assert_fake_crs_unknown(pool: &PgPool) {
        let present: bool =
            sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM stations WHERE crs = $1::bpchar)")
                .bind(FAKE_CRS)
                .fetch_one(pool)
                .await
                .expect("look up the fake code");
        assert!(
            !present,
            "{FAKE_CRS} must not be in this database's stations table"
        );
    }

    /// M3 residual (2026-10-01 review): station codes are stored trimmed,
    /// uppercased and deduplicated, on create and on update, so `" wok"`
    /// and `WOK` can no longer become two LDBWS polls.
    #[tokio::test]
    #[ignore = "requires a live database; run with `DATABASE_URL=... cargo test -p api \
                custom_line_station_codes_are_normalised_and_deduplicated_on_create_and_update \
                -- --ignored --test-threads=1`"]
    async fn custom_line_station_codes_are_normalised_and_deduplicated_on_create_and_update() {
        const USER: &str = "test-user-custom-line-normalise";
        let pool = connect().await;
        let raw_token = seed_session(&pool, USER).await;
        let router = test_router(test_app(pool.clone(), vec![]));

        let (status, created) = create_line_with_body(
            router.clone(),
            &raw_token,
            json!({
                "name": "Normalise Me",
                "operators": ["SW"],
                "stations": [" wok", "WOK", "clj ", "Wat"],
                "destinationCrsFilter": [" sur", "SUR"],
            }),
            &["WOK", "CLJ", "WAT", "SUR"],
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{created}");
        let id = created["id"].as_str().expect("created id").to_string();
        assert_eq!(
            stored_codes(&pool, &id).await,
            (
                vec!["WOK".to_string(), "CLJ".to_string(), "WAT".to_string()],
                vec!["SUR".to_string()]
            )
        );

        let added = ensure_stations(&["WOK", "WAT", "SUR"]).await;
        let (status, body) = mutate(
            router.clone(),
            "PUT",
            &id,
            Some(&raw_token),
            Some(json!({
                "name": "Normalise Me",
                "operators": ["SW"],
                "stations": ["sur", " SUR ", "wat"],
                "destinationCrsFilter": ["wok"],
            })),
        )
        .await;
        remove_stations(&added).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(
            stored_codes(&pool, &id).await,
            (
                vec!["SUR".to_string(), "WAT".to_string()],
                vec!["WOK".to_string()]
            )
        );

        // Two spellings of one station are one station, so this is below
        // the 2-station minimum.
        let (status, body) = create_line_with_body(
            router,
            &raw_token,
            json!({"name": "One Station", "operators": ["SW"], "stations": ["WOK", " wok"]}),
            &["WOK"],
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");

        cleanup_user(&pool, USER).await;
    }

    /// A well-formed but unknown CRS is refused with a 400 naming it, on
    /// create and when an update adds it; a station already stored on the
    /// line stays accepted on update even though the reference table
    /// doesn't hold it (so an unrelated rename can't fail over it).
    #[tokio::test]
    #[ignore = "requires a live database; run with `DATABASE_URL=... cargo test -p api \
                unknown_station_codes_are_rejected_but_already_stored_ones_survive_an_edit \
                -- --ignored --test-threads=1`"]
    async fn unknown_station_codes_are_rejected_but_already_stored_ones_survive_an_edit() {
        const USER: &str = "test-user-custom-line-unknown-crs";
        let pool = connect().await;
        assert_fake_crs_unknown(&pool).await;
        let raw_token = seed_session(&pool, USER).await;
        let router = test_router(test_app(pool.clone(), vec![]));

        let (status, body) = create_line_with_body(
            router.clone(),
            &raw_token,
            json!({"name": "Fake Stop", "operators": ["SW"], "stations": ["WOK", FAKE_CRS]}),
            &["WOK"],
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(
            body,
            Value::String(format!("'{FAKE_CRS}' is not a known station code"))
        );
        let count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM custom_lines WHERE user_id = $1")
            .bind(USER)
            .fetch_one(&pool)
            .await
            .expect("count lines");
        assert_eq!(count, 0, "nothing may be stored for a refused create");

        // A legacy line already holding the unknown code (written before
        // this check existed).
        let line = custom_lines::insert_custom_line(
            &pool,
            NewCustomLine {
                name: "Legacy Fake Stop".to_string(),
                operators: vec!["SW".to_string()],
                stations: vec!["WOK".to_string(), FAKE_CRS.to_string()],
                headcode_prefixes: vec![],
                destination_crs_filter: vec![],
            },
            USER,
        )
        .await
        .expect("insert legacy line");

        let added = ensure_stations(&["WOK"]).await;
        let (status, body) = mutate(
            router.clone(),
            "PUT",
            &line.id,
            Some(&raw_token),
            Some(json!({
                "name": "Renamed Legacy",
                "operators": ["SW"],
                "stations": ["WOK", FAKE_CRS.to_lowercase()],
            })),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");

        let (status, body) = mutate(
            router,
            "PUT",
            &line.id,
            Some(&raw_token),
            Some(json!({
                "name": "Renamed Legacy",
                "operators": ["SW"],
                "stations": ["WOK", FAKE_CRS, "QXZ"],
            })),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        remove_stations(&added).await;
        assert_eq!(
            body,
            Value::String("'QXZ' is not a known station code".to_string())
        );

        cleanup_user(&pool, USER).await;
    }

    #[tokio::test]
    #[ignore = "requires a live database; run with `DATABASE_URL=... cargo test -p api \
                creating_more_custom_lines_than_the_per_user_cap_is_rejected_with_400 \
                -- --ignored --test-threads=1`"]
    async fn creating_more_custom_lines_than_the_per_user_cap_is_rejected_with_400() {
        // The real cost this cap exists for is in another service entirely:
        // `aggregator`'s `run_cycle` reloads every custom line and
        // re-evaluates it (matcher, segment rebuild, status/stats writes)
        // every 60 seconds, forever. Before this cap, `create_line` enforced
        // only a non-empty name and >= 2 stations, so one user could script
        // thousands of creates and permanently degrade the cycle for
        // everyone.
        const USER: &str = "test-user-custom-line-cap";
        let pool = connect().await;
        let raw_token = seed_session(&pool, USER).await;

        // Seed the user right up to one BELOW the cap in a single statement,
        // so the two requests below exercise the exact boundary.
        sqlx::query(
            "INSERT INTO custom_lines \
                (id, name, operators, stations, headcode_prefixes, destination_crs_filter, \
                 user_id, created_at) \
             SELECT 'custom-cap-fixture-' || i, 'Cap Fixture ' || i, ARRAY['SW']::text[], \
                    ARRAY['WAT','SUR']::text[], ARRAY[]::text[], ARRAY[]::text[], $1, NOW() \
             FROM generate_series(1, $2::int) AS i",
        )
        .bind(USER)
        .bind(custom_lines::MAX_CUSTOM_LINES_PER_USER - 1)
        .execute(&pool)
        .await
        .expect("seed fixture custom lines");

        // The one that lands exactly ON the cap still succeeds.
        let (at_cap_status, _) = create_line_request(
            test_router(test_app(pool.clone(), vec![])),
            &raw_token,
            "Cap Boundary Line",
        )
        .await;

        // The next one is refused.
        let (over_cap_status, over_cap_body) = create_line_request(
            test_router(test_app(pool.clone(), vec![])),
            &raw_token,
            "One Too Many",
        )
        .await;

        let remaining: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM custom_lines WHERE user_id = $1")
                .bind(USER)
                .fetch_one(&pool)
                .await
                .expect("count fixture custom lines");
        cleanup_user(&pool, USER).await;

        assert_eq!(
            at_cap_status,
            StatusCode::OK,
            "a create that lands exactly on the cap must still succeed"
        );
        assert_eq!(
            over_cap_status,
            StatusCode::BAD_REQUEST,
            "exceeding the cap must be a client error, not a 500 or a silent success"
        );
        assert!(
            over_cap_body
                .as_str()
                .unwrap_or_default()
                .contains("maximum"),
            "the 400 body should tell the user what happened, got {over_cap_body:?}"
        );
        assert_eq!(
            remaining,
            custom_lines::MAX_CUSTOM_LINES_PER_USER,
            "the refused create must not have inserted a row"
        );
    }

    #[tokio::test]
    #[ignore = "requires a live database; see the plan's Global Constraints for the \
                DATABASE_URL incantation, then run with `cargo test -p api \
                no_session_cookie_is_rejected_with_401 -- --ignored --test-threads=1`"]
    async fn no_session_cookie_is_rejected_with_401() {
        let pool = connect().await;
        let router = test_router(test_app(pool, vec![]));

        // No fixture line even needs to exist: `AuthenticatedUser`'s own
        // extractor rejects before the handler -- and therefore before any
        // database lookup -- ever runs.
        let (status, _) = get_line(router, "custom-does-not-matter", None).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
    }

    #[tokio::test]
    #[ignore = "requires a live database; see the plan's Global Constraints for the \
                DATABASE_URL incantation, then run with `cargo test -p api \
                a_non_owner_session_gets_404_not_403 -- --ignored --test-threads=1`"]
    async fn a_non_owner_session_gets_404_not_403() {
        let pool = connect().await;

        seed_session(&pool, "TEST-GET-LINE-OWNER").await;
        let non_owner_token = seed_session(&pool, "TEST-GET-LINE-NON-OWNER").await;
        let line = custom_lines::insert_custom_line(
            &pool,
            NewCustomLine {
                name: "Test Non Owner Target Line".to_string(),
                operators: vec!["SW".to_string()],
                stations: vec!["WOK".to_string(), "CLJ".to_string()],
                headcode_prefixes: vec![],
                destination_crs_filter: vec![],
            },
            "TEST-GET-LINE-OWNER",
        )
        .await
        .expect("insert fixture line");

        let router = test_router(test_app(pool.clone(), vec![]));
        let (status, body) = get_line(router, &line.id, Some(&non_owner_token)).await;

        assert_eq!(status, StatusCode::NOT_FOUND);
        // Same message `update_line`/`delete_line` already use for "exists
        // but not yours" -- see this crate's Global Constraints: never a
        // distinguishing message for "exists but not mine" vs "doesn't
        // exist at all".
        assert_eq!(body, Value::String("custom line not found".to_string()));

        cleanup_user(&pool, "TEST-GET-LINE-OWNER").await;
        cleanup_user(&pool, "TEST-GET-LINE-NON-OWNER").await;
    }

    // A prior version of this test, `a_legacy_null_owner_row_gets_404_for_a_
    // real_caller`, seeded a NULL-`user_id` `custom_lines` row directly to
    // confirm a real caller still gets 404 against it. Migration
    // 20260901120000_custom_lines_owner_not_null.sql deleted every
    // surviving NULL-owner row and made the column NOT NULL (the repo
    // owner's explicit choice -- see that migration's header comment), so
    // that seed insert now fails at the database level before the route
    // under test ever runs -- the scenario is no longer constructible, and
    // `custom_lines::db_tests::custom_lines_user_id_column_rejects_null`
    // covers the constraint itself. `a_non_owner_session_gets_404_not_403`
    // above already exercises the same "exists but not this caller's" 404
    // path this test would otherwise duplicate.

    #[tokio::test]
    #[ignore = "requires a live database; see the plan's Global Constraints for the \
                DATABASE_URL incantation, then run with `cargo test -p api \
                a_nonexistent_id_gets_404_for_a_real_caller -- --ignored --test-threads=1`"]
    async fn a_nonexistent_id_gets_404_for_a_real_caller() {
        let pool = connect().await;

        let caller_token = seed_session(&pool, "TEST-GET-LINE-CALLER-2").await;

        let router = test_router(test_app(pool.clone(), vec![]));
        let (status, body) =
            get_line(router, "custom-totally-does-not-exist", Some(&caller_token)).await;

        assert_eq!(status, StatusCode::NOT_FOUND);
        assert_eq!(body, Value::String("custom line not found".to_string()));

        cleanup_user(&pool, "TEST-GET-LINE-CALLER-2").await;
    }

    #[tokio::test]
    #[ignore = "requires a live database; see the plan's Global Constraints for the \
                DATABASE_URL incantation, then run with `cargo test -p api \
                the_real_owner_gets_200_with_full_detail_and_is_owner_true -- --ignored --test-threads=1`"]
    async fn the_real_owner_gets_200_with_full_detail_and_is_owner_true() {
        let pool = connect().await;

        let owner_token = seed_session(&pool, "TEST-GET-LINE-REAL-OWNER").await;
        let line = custom_lines::insert_custom_line(
            &pool,
            NewCustomLine {
                name: "Test Owned Detail Line".to_string(),
                operators: vec!["SW".to_string(), "TW".to_string()],
                stations: vec!["WOK".to_string(), "CLJ".to_string()],
                headcode_prefixes: vec!["1A".to_string()],
                destination_crs_filter: vec!["WAT".to_string()],
            },
            "TEST-GET-LINE-REAL-OWNER",
        )
        .await
        .expect("insert fixture line");

        let router = test_router(test_app(pool.clone(), vec![]));
        let (status, body) = get_line(router, &line.id, Some(&owner_token)).await;

        assert_eq!(status, StatusCode::OK);
        let object = body.as_object().expect("200 body should be a JSON object");
        assert_eq!(
            object.get("id").and_then(Value::as_str),
            Some(line.id.as_str())
        );
        assert_eq!(
            object.get("name").and_then(Value::as_str),
            Some("Test Owned Detail Line")
        );
        assert_eq!(
            object
                .get("operators")
                .and_then(Value::as_array)
                .map(Vec::len),
            Some(2)
        );
        assert_eq!(
            object
                .get("stations")
                .and_then(Value::as_array)
                .map(Vec::len),
            Some(2)
        );
        assert_eq!(
            object
                .get("headcodePrefixes")
                .and_then(Value::as_array)
                .map(Vec::len),
            Some(1)
        );
        assert_eq!(
            object
                .get("destinationCrsFilter")
                .and_then(Value::as_array)
                .map(Vec::len),
            Some(1)
        );
        // `isOwner` was removed by the 2026-08-31 privacy hardening (a
        // `200` proved ownership back then) and REINSTATED by custom-line
        // group sharing, which made a `200` reachable for a granted
        // non-owner too. It is what the frontend's Edit/Delete gate reads,
        // so "true for the real owner" is the load-bearing half of that
        // pair -- see
        // `a_granted_group_member_gets_200_with_is_owner_false_and_no_shared_groups`
        // for the other.
        assert_eq!(object.get("isOwner").and_then(Value::as_bool), Some(true));
        // No grants exist for this line, so the owner's own "Shared with"
        // list is empty rather than absent.
        assert_eq!(
            object
                .get("sharedWithGroups")
                .and_then(Value::as_array)
                .map(Vec::len),
            Some(0)
        );

        cleanup_user(&pool, "TEST-GET-LINE-REAL-OWNER").await;
    }

    #[tokio::test]
    #[ignore = "requires a live database; see the plan's Global Constraints for the \
                DATABASE_URL incantation, then run with `cargo test -p api \
                a_granted_group_member_gets_200_with_is_owner_false_and_no_shared_groups \
                -- --ignored --test-threads=1`"]
    async fn a_granted_group_member_gets_200_with_is_owner_false_and_no_shared_groups() {
        // The HTTP-level version of the read-path widening: a fellow group
        // member gets the SAME full detail the owner does (design §3.5 --
        // full detail or nothing), but `isOwner: false` so no mutation
        // control is ever rendered for them, and an EMPTY
        // `sharedWithGroups` so they never learn which other groups the
        // owner shared this line into.
        let pool = connect().await;
        let owner_token = seed_session(&pool, "TEST-GET-LINE-GRANT-OWNER").await;
        let member_token = seed_session(&pool, "TEST-GET-LINE-GRANT-MEMBER").await;
        let stranger_token = seed_session(&pool, "TEST-GET-LINE-GRANT-STRANGER").await;

        let line = custom_lines::insert_custom_line(
            &pool,
            NewCustomLine {
                name: "Test Granted Detail Line".to_string(),
                operators: vec!["SW".to_string()],
                stations: vec!["WOK".to_string(), "CLJ".to_string()],
                headcode_prefixes: vec![],
                destination_crs_filter: vec![],
            },
            "TEST-GET-LINE-GRANT-OWNER",
        )
        .await
        .expect("insert fixture line");
        let group_id = crate::data::groups::create_group(
            &pool,
            "Get Line Grant Group",
            "TEST-GET-LINE-GRANT-OWNER",
        )
        .await
        .expect("create fixture group");
        sqlx::query(
            "INSERT INTO group_members (group_id, user_id, role) VALUES ($1, $2, 'member')",
        )
        .bind(&group_id)
        .bind("TEST-GET-LINE-GRANT-MEMBER")
        .execute(&pool)
        .await
        .expect("seed fixture membership");
        crate::data::groups::grant_custom_line(
            &pool,
            &group_id,
            &line.id,
            "TEST-GET-LINE-GRANT-OWNER",
        )
        .await
        .expect("seed fixture grant");

        let router = test_router(test_app(pool.clone(), vec![]));

        let (status, body) = get_line(router.clone(), &line.id, Some(&member_token)).await;
        assert_eq!(status, StatusCode::OK);
        let object = body.as_object().expect("200 body should be a JSON object");
        assert_eq!(
            object.get("name").and_then(Value::as_str),
            Some("Test Granted Detail Line")
        );
        assert_eq!(object.get("isOwner").and_then(Value::as_bool), Some(false));
        assert_eq!(
            object
                .get("sharedWithGroups")
                .and_then(Value::as_array)
                .map(Vec::len),
            Some(0),
            "a granted member must never learn which groups this line is shared into"
        );

        // The owner sees the grant reflected back on their own copy.
        let (status, body) = get_line(router.clone(), &line.id, Some(&owner_token)).await;
        assert_eq!(status, StatusCode::OK);
        let groups = body
            .get("sharedWithGroups")
            .and_then(Value::as_array)
            .expect("owner's sharedWithGroups");
        assert_eq!(groups.len(), 1, "got {groups:?}");
        assert_eq!(
            groups[0].get("name").and_then(Value::as_str),
            Some("Get Line Grant Group")
        );

        // Someone in no group at all is still completely shut out, with
        // the same 404 and the same message a nonexistent id gets.
        let (status, body) = get_line(router.clone(), &line.id, Some(&stranger_token)).await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        assert_eq!(body, Value::String("custom line not found".to_string()));

        // A grant conveys READ access and nothing else (design §5's first
        // non-goal). Pinned at the HTTP level, not left implicit in
        // "`update_custom_line`/`delete_custom_line` were not modified":
        // this is precisely the invariant a future refactor that "made the
        // write gate match the read gate" would break, and the existing
        // non-owner tests in this file use a plain stranger, so they would
        // keep passing through exactly that mistake.
        // Real stations, so the PUT gets past the station check and its
        // 404 comes from the ownership gate under test.
        let added = ensure_stations(&["WOK", "CLJ"]).await;
        let (status, body) = mutate(
            router.clone(),
            "PUT",
            &line.id,
            Some(&member_token),
            Some(serde_json::json!({
                "name": "Hijacked",
                "operators": ["SW"],
                "stations": ["WOK", "CLJ"],
            })),
        )
        .await;
        remove_stations(&added).await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        assert_eq!(body, Value::String("custom line not found".to_string()));

        let (status, body) = mutate(router, "DELETE", &line.id, Some(&member_token), None).await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        assert_eq!(body, Value::String("custom line not found".to_string()));

        let (still_named,): (String,) =
            sqlx::query_as("SELECT name FROM custom_lines WHERE id = $1")
                .bind(&line.id)
                .fetch_one(&pool)
                .await
                .expect("the line must still exist, unchanged");
        assert_eq!(still_named, "Test Granted Detail Line");

        sqlx::query("DELETE FROM groups WHERE id = $1")
            .bind(&group_id)
            .execute(&pool)
            .await
            .ok();
        for id in [
            "TEST-GET-LINE-GRANT-OWNER",
            "TEST-GET-LINE-GRANT-MEMBER",
            "TEST-GET-LINE-GRANT-STRANGER",
        ] {
            cleanup_user(&pool, id).await;
        }
    }

    #[tokio::test]
    #[ignore = "requires a live database; see the plan's Global Constraints for the \
                DATABASE_URL incantation, then run with `cargo test -p api \
                a_catalogue_id_still_404s_the_same_way_it_always_has -- --ignored --test-threads=1`"]
    async fn a_catalogue_id_still_404s_the_same_way_it_always_has() {
        let pool = connect().await;

        let caller_token = seed_session(&pool, "TEST-GET-LINE-CATALOGUE-CALLER").await;
        let catalogue_line = common::LineDefinition {
            id: "test-catalogue-line".to_string(),
            name: "Test Catalogue Line".to_string(),
            mode: "rail".to_string(),
            category: "main-line".to_string(),
            operators: vec!["SW".to_string()],
            stations: vec![
                common::Station {
                    crs: "WOK".to_string(),
                    tiploc: None,
                    role: "major".to_string(),
                    segment: None,
                },
                common::Station {
                    crs: "CLJ".to_string(),
                    tiploc: None,
                    role: "major".to_string(),
                    segment: None,
                },
            ],
            sample_stations: vec![],
            match_keywords: vec![],
            excluded_keywords: vec![],
            severity_overrides: HashMap::default(),
            destination_crs_filter: vec![],
            headcode_prefixes: vec![],
            full_coverage_enabled: false,
            pass_through: Vec::new(),
            crs_aliases: std::collections::BTreeMap::new(),
            trunk_for: Vec::new(),
            opens: None,
        };

        let router = test_router(test_app(pool.clone(), vec![catalogue_line]));
        // `get_custom_line` only ever queries `custom_lines`, so a
        // catalogue id -- never a row in that table -- 404s exactly the
        // way an unknown id does. Confirms this path is untouched by
        // this task's ownership check.
        let (status, body) = get_line(router, "test-catalogue-line", Some(&caller_token)).await;

        assert_eq!(status, StatusCode::NOT_FOUND);
        assert_eq!(body, Value::String("custom line not found".to_string()));

        cleanup_user(&pool, "TEST-GET-LINE-CATALOGUE-CALLER").await;
    }

    /// A minimal but valid catalogue line fixture, for tests that need to
    /// confirm catalogue entries survive `list_lines`'s custom-line
    /// scoping untouched -- see `a_catalogue_id_still_404s_the_same_way_it_always_has`
    /// above for the one prior inline literal this factors out (that test
    /// doesn't reuse this helper itself, since it's the sole earlier
    /// occurrence; the tests below need the same shape more than once).
    fn test_catalogue_line(id: &str, name: &str) -> common::LineDefinition {
        common::LineDefinition {
            id: id.to_string(),
            name: name.to_string(),
            mode: "rail".to_string(),
            category: "main-line".to_string(),
            operators: vec!["SW".to_string()],
            stations: vec![
                common::Station {
                    crs: "WOK".to_string(),
                    tiploc: None,
                    role: "major".to_string(),
                    segment: None,
                },
                common::Station {
                    crs: "CLJ".to_string(),
                    tiploc: None,
                    role: "major".to_string(),
                    segment: None,
                },
            ],
            sample_stations: vec![],
            match_keywords: vec![],
            excluded_keywords: vec![],
            severity_overrides: HashMap::default(),
            destination_crs_filter: vec![],
            headcode_prefixes: vec![],
            full_coverage_enabled: false,
            pass_through: Vec::new(),
            crs_aliases: std::collections::BTreeMap::new(),
            trunk_for: Vec::new(),
            opens: None,
        }
    }

    /// Seeds a fixture TfL-sourced `line_status` row (`queries::tfl_line_summaries`
    /// only ever reads rows with `source = 'tfl'`) with an id that has no
    /// NR/Darwin counterpart in `common::TFL_TO_NR_LINE_ID`, so
    /// `is_merged_into_nr_line` never suppresses it from `/public/lines`.
    async fn seed_tfl_line(pool: &PgPool, line_id: &str) {
        sqlx::query(
            "INSERT INTO line_status (line_id, name, mode_name, operators, statuses, source) \
             VALUES ($1, $2, 'tube', '{TfL}', '[]', 'tfl') \
             ON CONFLICT (line_id) DO UPDATE SET source = EXCLUDED.source",
        )
        .bind(line_id)
        .bind(format!("Test {line_id}"))
        .execute(pool)
        .await
        .expect("seed fixture tfl line_status row");
    }

    async fn cleanup_tfl_line(pool: &PgPool, line_id: &str) {
        sqlx::query("DELETE FROM line_status WHERE line_id = $1")
            .bind(line_id)
            .execute(pool)
            .await
            .expect("cleanup fixture tfl line_status row");
    }

    /// Issues `GET /public/lines`, optionally with a session cookie, and
    /// returns the parsed JSON array of `LineSummary` entries.
    async fn list_lines_request(
        router: axum::Router,
        raw_token: Option<&str>,
    ) -> (StatusCode, Vec<Value>) {
        let mut builder = Request::builder().uri("/public/lines");
        if let Some(token) = raw_token {
            builder = builder.header(header::COOKIE, format!("distant_signal_session={token}"));
        }
        let request = builder.body(Body::empty()).expect("build request");
        let response = router.oneshot(request).await.expect("oneshot request");
        let status = response.status();
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .expect("read body");
        let value: Value =
            serde_json::from_slice(&bytes).expect("list_lines response body is valid JSON");
        let array = value
            .as_array()
            .cloned()
            .expect("list_lines response body is a JSON array");
        (status, array)
    }

    /// Issues `GET /public/lines/{id}/definition`, optionally with a session
    /// cookie. Mirrors `get_line` above -- same request-building/body-shape
    /// handling, since `get_line_definition`'s error bodies are the same
    /// plain-text `(StatusCode, String)` shape.
    async fn get_line_definition(
        router: axum::Router,
        id: &str,
        raw_token: Option<&str>,
    ) -> (StatusCode, Value) {
        let mut builder = Request::builder().uri(format!("/public/lines/{id}/definition"));
        if let Some(token) = raw_token {
            builder = builder.header(header::COOKIE, format!("distant_signal_session={token}"));
        }
        let request = builder.body(Body::empty()).expect("build request");
        let response = router.oneshot(request).await.expect("oneshot request");
        let status = response.status();
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .expect("read body");
        let value = serde_json::from_slice(&bytes).unwrap_or_else(|_| {
            Value::String(String::from_utf8(bytes.to_vec()).expect("body is valid utf8"))
        });
        (status, value)
    }

    #[tokio::test]
    #[ignore = "requires a live database; see the plan's Global Constraints for the \
                DATABASE_URL incantation, then run with `cargo test -p api \
                get_line_definition_an_anonymous_caller_gets_404_for_a_custom_id -- --ignored --test-threads=1`"]
    async fn get_line_definition_an_anonymous_caller_gets_404_for_a_custom_id() {
        let pool = connect().await;

        seed_session(&pool, "TEST-GET-LINE-DEF-OWNER").await;
        let line = custom_lines::insert_custom_line(
            &pool,
            NewCustomLine {
                name: "Test Get Line Definition Anon Target".to_string(),
                operators: vec!["SW".to_string()],
                stations: vec!["WOK".to_string(), "CLJ".to_string()],
                headcode_prefixes: vec![],
                destination_crs_filter: vec![],
            },
            "TEST-GET-LINE-DEF-OWNER",
        )
        .await
        .expect("insert fixture line");

        // No session cookie at all -- unlike `get_line`, this route uses
        // `OptionalAuthenticatedUser`, so there is no 401 case; an anonymous
        // caller simply never owns any custom line, so this still 404s.
        let router = test_router(test_app(pool.clone(), vec![]));
        let (status, body) = get_line_definition(router, &line.id, None).await;

        assert_eq!(status, StatusCode::NOT_FOUND);
        assert_eq!(body, Value::String("line not found".to_string()));

        cleanup_user(&pool, "TEST-GET-LINE-DEF-OWNER").await;
    }

    #[tokio::test]
    #[ignore = "requires a live database; see the plan's Global Constraints for the \
                DATABASE_URL incantation, then run with `cargo test -p api \
                get_line_definition_a_non_owner_session_gets_404_not_403 -- --ignored --test-threads=1`"]
    async fn get_line_definition_a_non_owner_session_gets_404_not_403() {
        let pool = connect().await;

        seed_session(&pool, "TEST-GET-LINE-DEF-OWNER-2").await;
        let non_owner_token = seed_session(&pool, "TEST-GET-LINE-DEF-NON-OWNER").await;
        let line = custom_lines::insert_custom_line(
            &pool,
            NewCustomLine {
                name: "Test Get Line Definition Non Owner Target".to_string(),
                operators: vec!["SW".to_string()],
                stations: vec!["WOK".to_string(), "CLJ".to_string()],
                headcode_prefixes: vec![],
                destination_crs_filter: vec![],
            },
            "TEST-GET-LINE-DEF-OWNER-2",
        )
        .await
        .expect("insert fixture line");

        let router = test_router(test_app(pool.clone(), vec![]));
        let (status, body) = get_line_definition(router, &line.id, Some(&non_owner_token)).await;

        assert_eq!(status, StatusCode::NOT_FOUND);
        assert_eq!(body, Value::String("line not found".to_string()));

        cleanup_user(&pool, "TEST-GET-LINE-DEF-OWNER-2").await;
        cleanup_user(&pool, "TEST-GET-LINE-DEF-NON-OWNER").await;
    }

    // A prior version of this test, `get_line_definition_a_legacy_null_
    // owner_row_gets_404_for_a_real_caller`, seeded a NULL-`user_id`
    // `custom_lines` row directly to confirm a real caller still gets 404
    // against it. Migration 20260901120000_custom_lines_owner_not_null.sql
    // deleted every surviving NULL-owner row and made the column NOT NULL
    // (the repo owner's explicit choice -- see that migration's header
    // comment), so that seed insert now fails at the database level before
    // the route under test ever runs -- the scenario is no longer
    // constructible, and
    // `custom_lines::db_tests::custom_lines_user_id_column_rejects_null`
    // covers the constraint itself.
    // `get_line_definition_a_non_owner_session_gets_404_not_403` above
    // already exercises the same "exists but not this caller's" 404 path
    // this test would otherwise duplicate.

    #[tokio::test]
    #[ignore = "requires a live database; see the plan's Global Constraints for the \
                DATABASE_URL incantation, then run with `cargo test -p api \
                get_line_definition_a_nonexistent_id_gets_404 -- --ignored --test-threads=1`"]
    async fn get_line_definition_a_nonexistent_id_gets_404() {
        let pool = connect().await;

        let caller_token = seed_session(&pool, "TEST-GET-LINE-DEF-CALLER-2").await;

        let router = test_router(test_app(pool.clone(), vec![]));
        let (status, body) = get_line_definition(
            router,
            "custom-totally-does-not-exist-def",
            Some(&caller_token),
        )
        .await;

        assert_eq!(status, StatusCode::NOT_FOUND);
        assert_eq!(body, Value::String("line not found".to_string()));

        cleanup_user(&pool, "TEST-GET-LINE-DEF-CALLER-2").await;
    }

    #[tokio::test]
    #[ignore = "requires a live database; see the plan's Global Constraints for the \
                DATABASE_URL incantation, then run with `cargo test -p api \
                get_line_definition_the_real_owner_gets_200 -- --ignored --test-threads=1`"]
    async fn get_line_definition_the_real_owner_gets_200() {
        let pool = connect().await;

        let owner_token = seed_session(&pool, "TEST-GET-LINE-DEF-REAL-OWNER").await;
        let line = custom_lines::insert_custom_line(
            &pool,
            NewCustomLine {
                name: "Test Get Line Definition Owned Line".to_string(),
                operators: vec!["SW".to_string(), "TW".to_string()],
                stations: vec!["WOK".to_string(), "CLJ".to_string()],
                headcode_prefixes: vec!["1A".to_string()],
                destination_crs_filter: vec!["WAT".to_string()],
            },
            "TEST-GET-LINE-DEF-REAL-OWNER",
        )
        .await
        .expect("insert fixture line");

        let router = test_router(test_app(pool.clone(), vec![]));
        let (status, body) = get_line_definition(router, &line.id, Some(&owner_token)).await;

        assert_eq!(status, StatusCode::OK);
        let object = body.as_object().expect("200 body should be a JSON object");
        assert_eq!(
            object
                .get("stations")
                .and_then(Value::as_array)
                .map(Vec::len),
            Some(2)
        );
        assert_eq!(
            object
                .get("operators")
                .and_then(Value::as_array)
                .map(Vec::len),
            Some(2)
        );

        cleanup_user(&pool, "TEST-GET-LINE-DEF-REAL-OWNER").await;
    }

    #[tokio::test]
    #[ignore = "requires a live database; see the plan's Global Constraints for the \
                DATABASE_URL incantation, then run with `cargo test -p api \
                get_line_definition_a_granted_group_member_gets_200_but_a_non_member_404s \
                -- --ignored --test-threads=1`"]
    async fn get_line_definition_a_granted_group_member_gets_200_but_a_non_member_404s() {
        // `get_line_definition` is the fourth of the read gates custom-line
        // group sharing widened, and the easiest one to forget: unlike
        // `get_line` it takes `OptionalAuthenticatedUser` and serves
        // catalogue ids to anyone, so its custom branch is a narrow strip
        // of code with two very different callers passing through it.
        let pool = connect().await;
        seed_session(&pool, "TEST-GET-DEF-GRANT-OWNER").await;
        let member_token = seed_session(&pool, "TEST-GET-DEF-GRANT-MEMBER").await;
        let stranger_token = seed_session(&pool, "TEST-GET-DEF-GRANT-STRANGER").await;

        let line = custom_lines::insert_custom_line(
            &pool,
            NewCustomLine {
                name: "Test Granted Definition Line".to_string(),
                operators: vec!["SW".to_string()],
                stations: vec!["WOK".to_string(), "CLJ".to_string()],
                headcode_prefixes: vec![],
                destination_crs_filter: vec![],
            },
            "TEST-GET-DEF-GRANT-OWNER",
        )
        .await
        .expect("insert fixture line");
        let group_id = crate::data::groups::create_group(
            &pool,
            "Get Definition Grant Group",
            "TEST-GET-DEF-GRANT-OWNER",
        )
        .await
        .expect("create fixture group");
        sqlx::query(
            "INSERT INTO group_members (group_id, user_id, role) VALUES ($1, $2, 'member')",
        )
        .bind(&group_id)
        .bind("TEST-GET-DEF-GRANT-MEMBER")
        .execute(&pool)
        .await
        .expect("seed fixture membership");
        crate::data::groups::grant_custom_line(
            &pool,
            &group_id,
            &line.id,
            "TEST-GET-DEF-GRANT-OWNER",
        )
        .await
        .expect("seed fixture grant");

        let router = test_router(test_app(pool.clone(), vec![]));

        let (status, body) =
            get_line_definition(router.clone(), &line.id, Some(&member_token)).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(
            body.get("stations").and_then(Value::as_array).map(Vec::len),
            Some(2)
        );

        // A logged-in caller in none of the owner's groups, and an
        // anonymous one, both get the identical 404 an unknown id gets.
        let (status, body) =
            get_line_definition(router.clone(), &line.id, Some(&stranger_token)).await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        assert_eq!(body, Value::String("line not found".to_string()));
        let (status, _) = get_line_definition(router, &line.id, None).await;
        assert_eq!(status, StatusCode::NOT_FOUND);

        sqlx::query("DELETE FROM groups WHERE id = $1")
            .bind(&group_id)
            .execute(&pool)
            .await
            .ok();
        for id in [
            "TEST-GET-DEF-GRANT-OWNER",
            "TEST-GET-DEF-GRANT-MEMBER",
            "TEST-GET-DEF-GRANT-STRANGER",
        ] {
            cleanup_user(&pool, id).await;
        }
    }

    #[tokio::test]
    #[ignore = "requires a live database; see the plan's Global Constraints for the \
                DATABASE_URL incantation, then run with `cargo test -p api \
                get_line_definition_a_catalogue_id_returns_regardless_of_session -- --ignored --test-threads=1`"]
    async fn get_line_definition_a_catalogue_id_returns_regardless_of_session() {
        let pool = connect().await;

        let catalogue_line = test_catalogue_line(
            "test-get-line-def-catalogue",
            "Test Get Line Definition Catalogue",
        );

        // Anonymous caller.
        let anon_router = test_router(test_app(pool.clone(), vec![catalogue_line.clone()]));
        let (anon_status, anon_body) =
            get_line_definition(anon_router, "test-get-line-def-catalogue", None).await;

        assert_eq!(anon_status, StatusCode::OK);
        let anon_object = anon_body
            .as_object()
            .expect("200 body should be a JSON object");
        assert_eq!(
            anon_object
                .get("stations")
                .and_then(Value::as_array)
                .map(Vec::len),
            Some(2)
        );
        assert_eq!(
            anon_object
                .get("operators")
                .and_then(Value::as_array)
                .map(Vec::len),
            Some(1)
        );

        // Authenticated caller, who owns nothing related to this id -- the
        // catalogue-first branch returns before ever touching
        // `custom_lines`, so this is unaffected by session state or
        // ownership either way.
        let caller_token = seed_session(&pool, "TEST-GET-LINE-DEF-CATALOGUE-CALLER").await;
        let auth_router = test_router(test_app(pool.clone(), vec![catalogue_line]));
        let (auth_status, auth_body) = get_line_definition(
            auth_router,
            "test-get-line-def-catalogue",
            Some(&caller_token),
        )
        .await;

        assert_eq!(auth_status, StatusCode::OK);
        assert_eq!(anon_body, auth_body);

        cleanup_user(&pool, "TEST-GET-LINE-DEF-CATALOGUE-CALLER").await;
    }

    #[tokio::test]
    #[ignore = "requires a live database; see the plan's Global Constraints for the \
                DATABASE_URL incantation, then run with `cargo test -p api \
                an_anonymous_caller_sees_catalogue_and_tfl_entries_but_no_custom_lines -- --ignored --test-threads=1`"]
    async fn an_anonymous_caller_sees_catalogue_and_tfl_entries_but_no_custom_lines() {
        let pool = connect().await;

        seed_tfl_line(&pool, "test-list-lines-anon-tfl").await;
        // A custom line owned by someone else exists in the database, to
        // prove an anonymous caller sees zero custom-line entries -- not
        // just "none owned by them" -- even when the table is non-empty.
        seed_session(&pool, "TEST-LIST-LINES-ANON-BYSTANDER").await;
        custom_lines::insert_custom_line(
            &pool,
            NewCustomLine {
                name: "Test Anon Bystander Line".to_string(),
                operators: vec!["SW".to_string()],
                stations: vec!["WOK".to_string(), "CLJ".to_string()],
                headcode_prefixes: vec![],
                destination_crs_filter: vec![],
            },
            "TEST-LIST-LINES-ANON-BYSTANDER",
        )
        .await
        .expect("insert fixture custom line");

        let catalogue_line = test_catalogue_line(
            "test-list-lines-anon-catalogue",
            "Test List Lines Anon Catalogue",
        );
        let router = test_router(test_app(pool.clone(), vec![catalogue_line]));
        let (status, body) = list_lines_request(router, None).await;

        assert_eq!(status, StatusCode::OK);
        assert!(
            body.iter()
                .any(|entry| entry.get("id").and_then(Value::as_str)
                    == Some("test-list-lines-anon-catalogue")
                    && entry.get("source").and_then(Value::as_str) == Some("catalogue")),
            "catalogue entry missing from anonymous response: {body:?}"
        );
        assert!(
            body.iter()
                .any(|entry| entry.get("id").and_then(Value::as_str)
                    == Some("test-list-lines-anon-tfl")
                    && entry.get("source").and_then(Value::as_str) == Some("tfl")),
            "tfl entry missing from anonymous response: {body:?}"
        );
        assert_eq!(
            body.iter()
                .filter(|entry| entry.get("source").and_then(Value::as_str) == Some("custom"))
                .count(),
            0,
            "anonymous caller should see zero custom-line entries: {body:?}"
        );

        cleanup_tfl_line(&pool, "test-list-lines-anon-tfl").await;
        cleanup_user(&pool, "TEST-LIST-LINES-ANON-BYSTANDER").await;
    }

    #[tokio::test]
    #[ignore = "requires a live database; see the plan's Global Constraints for the \
                DATABASE_URL incantation, then run with `cargo test -p api \
                list_lines_cache_control_is_public_for_anonymous_and_private_for_authenticated_callers \
                -- --ignored --test-threads=1`"]
    async fn list_lines_cache_control_is_public_for_anonymous_and_private_for_authenticated_callers()
     {
        // Regression for "Whole-table dumps served uncached to anonymous
        // callers": the anonymous response (catalogue + TfL only) is a
        // slow-changing whole-table dump, safe to cache publicly. But this
        // route's body varies per caller once authenticated -- it splices
        // in the caller's own private custom lines (see `list_lines`'s own
        // doc comment) -- so an authenticated response must never carry
        // that same public, shared-cacheable header: doing so would risk
        // one user's private custom-line list being served back to a
        // different caller by an intermediary cache.
        let pool = connect().await;
        let raw_token = seed_session(&pool, "TEST-LIST-LINES-CACHE-CONTROL-USER").await;

        let router = test_router(test_app(pool.clone(), vec![]));

        let anon_response = router
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/public/lines")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(anon_response.status(), StatusCode::OK);
        assert_eq!(
            anon_response
                .headers()
                .get(header::CACHE_CONTROL)
                .and_then(|v| v.to_str().ok()),
            Some(LINES_PUBLIC_CACHE_CONTROL),
            "an anonymous request must get a public, positive-max-age Cache-Control"
        );

        let auth_response = router
            .oneshot(
                Request::builder()
                    .uri("/public/lines")
                    .header(
                        header::COOKIE,
                        format!("distant_signal_session={raw_token}"),
                    )
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(auth_response.status(), StatusCode::OK);
        assert_eq!(
            auth_response
                .headers()
                .get(header::CACHE_CONTROL)
                .and_then(|v| v.to_str().ok()),
            Some(LINES_PRIVATE_CACHE_CONTROL),
            "an authenticated request's session-dependent body must never be marked publicly \
             cacheable"
        );

        cleanup_user(&pool, "TEST-LIST-LINES-CACHE-CONTROL-USER").await;
    }

    #[tokio::test]
    #[ignore = "requires a live database; see the plan's Global Constraints for the \
                DATABASE_URL incantation, then run with `cargo test -p api \
                a_logged_in_caller_sees_only_their_own_custom_line_in_the_list -- --ignored --test-threads=1`"]
    async fn a_logged_in_caller_sees_only_their_own_custom_line_in_the_list() {
        let pool = connect().await;

        let owner_token = seed_session(&pool, "TEST-LIST-LINES-OWNER").await;
        seed_session(&pool, "TEST-LIST-LINES-OTHER-OWNER").await;

        let own_line = custom_lines::insert_custom_line(
            &pool,
            NewCustomLine {
                name: "Test List Lines Own Line".to_string(),
                operators: vec!["SW".to_string()],
                stations: vec!["WOK".to_string(), "CLJ".to_string()],
                headcode_prefixes: vec![],
                destination_crs_filter: vec![],
            },
            "TEST-LIST-LINES-OWNER",
        )
        .await
        .expect("insert fixture owned line");

        let other_line = custom_lines::insert_custom_line(
            &pool,
            NewCustomLine {
                name: "Test List Lines Other User's Line".to_string(),
                operators: vec!["SW".to_string()],
                stations: vec!["WOK".to_string(), "CLJ".to_string()],
                headcode_prefixes: vec![],
                destination_crs_filter: vec![],
            },
            "TEST-LIST-LINES-OTHER-OWNER",
        )
        .await
        .expect("insert fixture other-owner line");

        let catalogue_line = test_catalogue_line(
            "test-list-lines-owner-catalogue",
            "Test List Lines Owner Catalogue",
        );
        let router = test_router(test_app(pool.clone(), vec![catalogue_line]));
        let (status, body) = list_lines_request(router, Some(&owner_token)).await;

        assert_eq!(status, StatusCode::OK);
        assert!(
            body.iter()
                .any(|entry| entry.get("id").and_then(Value::as_str)
                    == Some("test-list-lines-owner-catalogue")
                    && entry.get("source").and_then(Value::as_str) == Some("catalogue")),
            "catalogue entry missing from authenticated response: {body:?}"
        );
        assert!(
            body.iter()
                .any(
                    |entry| entry.get("id").and_then(Value::as_str) == Some(own_line.id.as_str())
                        && entry.get("source").and_then(Value::as_str) == Some("custom")
                ),
            "caller's own custom line missing from response: {body:?}"
        );
        assert!(
            !body.iter().any(
                |entry| entry.get("id").and_then(Value::as_str) == Some(other_line.id.as_str())
            ),
            "another user's custom line leaked into the response: {body:?}"
        );

        cleanup_user(&pool, "TEST-LIST-LINES-OWNER").await;
        cleanup_user(&pool, "TEST-LIST-LINES-OTHER-OWNER").await;
    }

    #[tokio::test]
    #[ignore = "requires a live database; see the plan's Global Constraints for the \
                DATABASE_URL incantation, then run with `cargo test -p api \
                catalogue_and_tfl_entries_are_identical_regardless_of_session_state -- --ignored --test-threads=1`"]
    async fn catalogue_and_tfl_entries_are_identical_regardless_of_session_state() {
        let pool = connect().await;

        seed_tfl_line(&pool, "test-list-lines-session-tfl").await;
        let caller_token = seed_session(&pool, "TEST-LIST-LINES-SESSION-STATE").await;
        // Owns a custom line too, so the comparison below has to actively
        // exclude the "custom" source to hold -- proving the non-custom
        // sections, specifically, are what's unaffected by session state.
        custom_lines::insert_custom_line(
            &pool,
            NewCustomLine {
                name: "Test Session State Own Line".to_string(),
                operators: vec!["SW".to_string()],
                stations: vec!["WOK".to_string(), "CLJ".to_string()],
                headcode_prefixes: vec![],
                destination_crs_filter: vec![],
            },
            "TEST-LIST-LINES-SESSION-STATE",
        )
        .await
        .expect("insert fixture owned line");

        let catalogue_line = test_catalogue_line(
            "test-list-lines-session-catalogue",
            "Test List Lines Session Catalogue",
        );

        let anon_router = test_router(test_app(pool.clone(), vec![catalogue_line.clone()]));
        let (anon_status, anon_body) = list_lines_request(anon_router, None).await;

        let auth_router = test_router(test_app(pool.clone(), vec![catalogue_line]));
        let (auth_status, auth_body) = list_lines_request(auth_router, Some(&caller_token)).await;

        assert_eq!(anon_status, StatusCode::OK);
        assert_eq!(auth_status, StatusCode::OK);

        let non_custom = |body: &[Value]| -> Vec<Value> {
            body.iter()
                .filter(|entry| entry.get("source").and_then(Value::as_str) != Some("custom"))
                .cloned()
                .collect()
        };
        assert_eq!(
            non_custom(&anon_body),
            non_custom(&auth_body),
            "catalogue/tfl entries differed between anonymous and authenticated callers"
        );
        // Sanity: the authenticated caller's custom line is in fact present
        // (so the equality above isn't vacuously true because both sides
        // happened to have no custom entries at all).
        assert!(
            auth_body
                .iter()
                .any(|entry| entry.get("source").and_then(Value::as_str) == Some("custom"))
        );

        cleanup_tfl_line(&pool, "test-list-lines-session-tfl").await;
        cleanup_user(&pool, "TEST-LIST-LINES-SESSION-STATE").await;
    }

    async fn delete_schedule_population_fixture(pool: &PgPool, line_id: &str) {
        sqlx::query("DELETE FROM schedule_line_population WHERE line_id = $1")
            .bind(line_id)
            .execute(pool)
            .await
            .expect("cleanup fixture schedule_line_population rows");
    }

    /// `queries::list_line_train_entries`' SQL projection must reproduce
    /// exactly what the Rust `first_and_last_tiploc` / `entry.get(..)` walk
    /// it replaced did, for every entry shape -- including the degenerate
    /// ones (missing/empty/null calling points, non-string tiploc/uid) --
    /// and keep the published array order.
    #[tokio::test]
    #[ignore = "requires a live database; see the plan's Global Constraints for the \
                DATABASE_URL incantation, then run with `cargo test -p api \
                list_line_train_entries_projects -- --ignored --test-threads=1`"]
    async fn list_line_train_entries_projects_uid_calling_points_and_endpoint_tiplocs() {
        const LINE: &str = "test-line-train-entries-projection";
        let pool = connect().await;
        delete_schedule_population_fixture(&pool, LINE).await;
        let date = chrono::NaiveDate::from_ymd_opt(2026, 1, 2).unwrap();

        assert!(
            queries::list_line_train_entries(&pool, LINE, date, None)
                .await
                .unwrap()
                .is_none(),
            "no row is None (the route's 404)"
        );

        let population = serde_json::json!([
            {"uid": "C1", "calling_points": [
                {"tiploc": "KNGX", "kind": "Origin"},
                {"tiploc": "PBRO", "kind": "Intermediate"},
                {"tiploc": "YORK", "kind": "Terminate"},
            ]},
            {"uid": "C2", "calling_points": [{"tiploc": "KNGX", "kind": "Origin"}]},
            {"uid": "C3"},
            {"uid": "C4", "calling_points": []},
            {"uid": "C5", "calling_points": null},
            {"uid": 7, "calling_points": [{"tiploc": 1}, {"kind": "Terminate"}]},
            {"calling_points": [{"tiploc": "EUSTON"}]},
        ]);
        queries::upsert_schedule_line_population(&pool, LINE, date, &population.to_string())
            .await
            .unwrap();

        let rows = queries::list_line_train_entries(&pool, LINE, date, None)
            .await
            .unwrap()
            .expect("row exists")
            .entries;
        let s = |v: &str| Some(v.to_string());
        let as_value = |text: &Option<String>| -> Value {
            text.as_deref()
                .map_or(Value::Null, |t| serde_json::from_str(t).unwrap())
        };
        // (uid, string uid, calling points, first tiploc, last tiploc)
        type Projected = (Value, Option<String>, Value, Option<String>, Option<String>);
        let got: Vec<Projected> = rows
            .iter()
            .map(|r| {
                (
                    as_value(&r.uid_json),
                    r.uid.clone(),
                    as_value(&r.calling_points_json),
                    r.first_tiploc.clone(),
                    r.last_tiploc.clone(),
                )
            })
            .collect();
        let entries = population.as_array().unwrap();
        let cps = |i: usize| {
            entries[i]
                .get("calling_points")
                .cloned()
                .unwrap_or(Value::Null)
        };
        assert_eq!(
            got,
            vec![
                (json!("C1"), s("C1"), cps(0), s("KNGX"), s("YORK")),
                (json!("C2"), s("C2"), cps(1), s("KNGX"), s("KNGX")),
                (json!("C3"), s("C3"), Value::Null, None, None),
                (json!("C4"), s("C4"), json!([]), None, None),
                (json!("C5"), s("C5"), Value::Null, None, None),
                (json!(7), None, cps(5), None, None),
                (Value::Null, None, cps(6), s("EUSTON"), s("EUSTON")),
            ]
        );

        // An empty population is Some(empty), not the 404's None.
        queries::upsert_schedule_line_population(&pool, LINE, date, "[]")
            .await
            .unwrap();
        let rows = queries::list_line_train_entries(&pool, LINE, date, None)
            .await
            .unwrap()
            .expect("row exists")
            .entries;
        assert!(rows.is_empty());

        delete_schedule_population_fixture(&pool, LINE).await;
    }

    /// Issues `GET /public/lines/{id}/schedule`, with an optional
    /// `?date=` query string. Mirrors `get_line_definition`'s own
    /// request-building/body-shape handling.
    async fn get_line_schedule(
        router: axum::Router,
        id: &str,
        date: Option<&str>,
    ) -> (StatusCode, Value) {
        let uri = match date {
            Some(date) => format!("/public/lines/{id}/schedule?date={date}"),
            None => format!("/public/lines/{id}/schedule"),
        };
        let request = Request::builder()
            .uri(uri)
            .body(Body::empty())
            .expect("build request");
        let response = router.oneshot(request).await.expect("oneshot request");
        let status = response.status();
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .expect("read body");
        let value = serde_json::from_slice(&bytes).unwrap_or_else(|_| {
            Value::String(String::from_utf8(bytes.to_vec()).expect("body is valid utf8"))
        });
        (status, value)
    }

    #[tokio::test]
    #[ignore = "requires a live database; see the plan's Global Constraints for the \
                DATABASE_URL incantation, then run with `cargo test -p api \
                schedule_no_row_for_the_line_and_date_is_404_naming_both -- --ignored --test-threads=1`"]
    async fn schedule_no_row_for_the_line_and_date_is_404_naming_both() {
        let pool = connect().await;
        delete_schedule_population_fixture(&pool, "test-schedule-2a-missing").await;

        let router = test_router(test_app(pool.clone(), vec![]));
        let (status, body) = get_line_schedule(router, "test-schedule-2a-missing", None).await;

        assert_eq!(status, StatusCode::NOT_FOUND);
        let body = body
            .as_str()
            .expect("404 body is a plain string")
            .to_string();
        assert!(body.contains("test-schedule-2a-missing"), "body: {body}");
    }

    #[tokio::test]
    #[ignore = "requires a live database; see the plan's Global Constraints for the \
                DATABASE_URL incantation, then run with `cargo test -p api \
                schedule_a_row_for_today_returns_the_raw_population_json_unchanged -- --ignored --test-threads=1`"]
    async fn schedule_a_row_for_today_returns_the_raw_population_json_unchanged() {
        let pool = connect().await;
        delete_schedule_population_fixture(&pool, "test-schedule-2a-today").await;

        let today = crate::routes::london_today();
        let population = serde_json::json!([
            {
                "uid": "C12345",
                "calling_points": [
                    {
                        "tiploc": "WATRLMN",
                        "kind": "origin",
                        "booked_arrival": null,
                        "booked_departure": "08:15:00",
                        "is_half_minute_arrival": false,
                        "is_half_minute_departure": false
                    }
                ]
            }
        ]);
        sqlx::query(
            "INSERT INTO schedule_line_population (line_id, service_date, population) \
             VALUES ($1, $2, $3)",
        )
        .bind("test-schedule-2a-today")
        .bind(today)
        .bind(&population)
        .execute(&pool)
        .await
        .expect("seed fixture population row");

        let router = test_router(test_app(pool.clone(), vec![]));
        let (status, body) = get_line_schedule(router, "test-schedule-2a-today", None).await;

        assert_eq!(status, StatusCode::OK);
        // Byte-for-byte the same JSON that was stored -- including its
        // snake_case keys, unchanged -- proving this route is a true
        // pass-through, not a re-shaping.
        assert_eq!(body, population);

        delete_schedule_population_fixture(&pool, "test-schedule-2a-today").await;
    }

    #[tokio::test]
    #[ignore = "requires a live database; see the plan's Global Constraints for the \
                DATABASE_URL incantation, then run with `cargo test -p api \
                schedule_an_explicit_date_query_param_selects_that_date_not_today -- --ignored --test-threads=1`"]
    async fn schedule_an_explicit_date_query_param_selects_that_date_not_today() {
        let pool = connect().await;
        delete_schedule_population_fixture(&pool, "test-schedule-2a-explicit-date").await;

        let requested = chrono::NaiveDate::from_ymd_opt(2026, 1, 2).unwrap();
        let population = serde_json::json!([{"uid": "C99999", "calling_points": []}]);
        sqlx::query(
            "INSERT INTO schedule_line_population (line_id, service_date, population) \
             VALUES ($1, $2, $3)",
        )
        .bind("test-schedule-2a-explicit-date")
        .bind(requested)
        .bind(&population)
        .execute(&pool)
        .await
        .expect("seed fixture population row");

        let router = test_router(test_app(pool.clone(), vec![]));
        let (status, body) =
            get_line_schedule(router, "test-schedule-2a-explicit-date", Some("2026-01-02")).await;

        assert_eq!(status, StatusCode::OK);
        assert_eq!(body, population);

        delete_schedule_population_fixture(&pool, "test-schedule-2a-explicit-date").await;
    }

    #[tokio::test]
    #[ignore = "requires a live database; see the plan's Global Constraints for the \
                DATABASE_URL incantation, then run with `cargo test -p api \
                schedule_a_row_only_for_a_different_date_is_still_404_today -- --ignored --test-threads=1`"]
    async fn schedule_a_row_only_for_a_different_date_is_still_404_today() {
        let pool = connect().await;
        delete_schedule_population_fixture(&pool, "test-schedule-2a-stale").await;

        let yesterday = crate::routes::london_today() - chrono::Duration::days(1);
        sqlx::query(
            "INSERT INTO schedule_line_population (line_id, service_date, population) \
             VALUES ($1, $2, '[]')",
        )
        .bind("test-schedule-2a-stale")
        .bind(yesterday)
        .execute(&pool)
        .await
        .expect("seed a stale fixture row");

        let router = test_router(test_app(pool.clone(), vec![]));
        let (status, _) = get_line_schedule(router, "test-schedule-2a-stale", None).await;

        assert_eq!(status, StatusCode::NOT_FOUND);

        delete_schedule_population_fixture(&pool, "test-schedule-2a-stale").await;
    }

    #[tokio::test]
    #[ignore = "requires a live database; see the plan's Global Constraints for the \
                DATABASE_URL incantation, then run with `cargo test -p api \
                schedule_uses_london_local_today_not_bare_utc -- --ignored --test-threads=1`"]
    async fn schedule_uses_london_local_today_not_bare_utc() {
        // Regression for the 19-pass review's Medium finding: this route
        // used to key its lookup off `chrono::Utc::now().date_naive()`,
        // exactly the bug `routes::trains`'s `london_now` split (a628841)
        // already fixed for `/trains/search` -- during the roughly-hour-
        // long window where UTC's calendar day still lags London's (every
        // night of British Summer Time, 23:00-00:00 UTC = 00:00-01:00
        // London), a bare-UTC "today" is one day behind, so this route
        // served yesterday's CIF-derived line schedule or 404'd for the
        // first hour of every service day.
        let pool = connect().await;
        delete_schedule_population_fixture(&pool, "test-schedule-2a-utc-gap").await;

        let utc_today = chrono::Utc::now().date_naive();
        let london_today = crate::routes::london_today();

        if utc_today == london_today {
            // Outside the UTC/London date-boundary gap right now -- see
            // `routes::departures::tests::schedule_departures_uses_london_local_today_not_bare_utc`
            // for the identical, established skip pattern. True no-op, not
            // lost coverage.
            return;
        }

        // Inside the gap: seed a row keyed ONLY by the wrong, bare-UTC
        // date. If the route regresses to `Utc::now().date_naive()` it
        // will find this row and return 200; the fix must 404 instead.
        sqlx::query(
            "INSERT INTO schedule_line_population (line_id, service_date, population) \
             VALUES ($1, $2, '[]')",
        )
        .bind("test-schedule-2a-utc-gap")
        .bind(utc_today)
        .execute(&pool)
        .await
        .expect("seed a bare-UTC-dated fixture row");

        let router = test_router(test_app(pool.clone(), vec![]));
        let (status, _) = get_line_schedule(router, "test-schedule-2a-utc-gap", None).await;

        assert_eq!(
            status,
            StatusCode::NOT_FOUND,
            "a row keyed by bare UTC \"today\" must not satisfy a London-local \"today\" \
             lookup during the UTC/London date gap; if this fails, the route has regressed \
             to `Utc::now().date_naive()`"
        );

        delete_schedule_population_fixture(&pool, "test-schedule-2a-utc-gap").await;
    }

    #[test]
    fn parse_scope_accepts_the_documented_values_and_rejects_the_rest() {
        let v = |s: &[&str]| Some(s.iter().map(ToString::to_string).collect::<Vec<_>>());
        assert_eq!(parse_scope(None), Ok(None));
        assert_eq!(parse_scope(Some("line")), Ok(v(&["line"])));
        assert_eq!(parse_scope(Some("line,shared")), Ok(v(&["line", "shared"])));
        assert_eq!(
            parse_scope(Some(" Line , SHARED ")),
            Ok(v(&["line", "shared"]))
        );
        assert_eq!(
            parse_scope(Some("all")),
            Ok(v(&["line", "shared", "touch"]))
        );
        assert_eq!(
            parse_scope(Some("line,all")),
            Ok(v(&["line", "shared", "touch"]))
        );
        assert!(parse_scope(Some("")).is_err());
        assert!(parse_scope(Some("line,bogus")).is_err());
    }

    /// Issues a GET and returns its status, `x-scope-applied` header and
    /// JSON body.
    async fn get_with_scope_header(
        router: axum::Router,
        uri: &str,
    ) -> (StatusCode, Option<String>, Value) {
        let request = Request::builder()
            .uri(uri)
            .body(Body::empty())
            .expect("build request");
        let response = router.oneshot(request).await.expect("oneshot request");
        let status = response.status();
        let header = response
            .headers()
            .get(SCOPE_APPLIED_HEADER)
            .map(|v| v.to_str().expect("ascii header").to_string());
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .expect("read body");
        let value = serde_json::from_slice(&bytes).unwrap_or_else(|_| {
            Value::String(String::from_utf8(bytes.to_vec()).expect("body is valid utf8"))
        });
        (status, header, value)
    }

    /// `?scope=` on `/trains` and `/schedule`: filtered in SQL when the
    /// population carries train membership, every entry with
    /// `x-scope-applied: false` when it predates it, and no header and no
    /// filtering without `?scope=` (the unchanged default).
    #[tokio::test]
    #[ignore = "requires a live database; see the plan's Global Constraints for the \
                DATABASE_URL incantation, then run with `cargo test -p api \
                line_scope_filter -- --ignored --test-threads=1`"]
    async fn line_scope_filter_on_trains_and_schedule() {
        const NEW: &str = "test-line-scope-new";
        const OLD: &str = "test-line-scope-old";
        let pool = connect().await;
        delete_schedule_population_fixture(&pool, NEW).await;
        delete_schedule_population_fixture(&pool, OLD).await;
        let date = "2026-01-03";
        let service_date = chrono::NaiveDate::from_ymd_opt(2026, 1, 3).unwrap();
        let cp = json!([{"tiploc": "WATRLMN", "kind": "Origin", "booked_departure": "08:00:00"}]);
        let new_population = json!([
            {"uid": "TS-LINE", "calling_points": cp, "scope": "line", "run_first_crs": "WAT",
             "run_last_crs": "WEY", "direction": "down",
             "line_due": {"time": "08:00:00", "day_offset": 0}},
            {"uid": "TS-TOUCH", "calling_points": cp, "scope": "touch",
             "line_due": {"time": "23:59:00", "day_offset": 1}},
            {"uid": "TS-SHARED", "calling_points": cp, "scope": "shared", "run_first_crs": "WOK",
             "run_last_crs": "WAT", "direction": "up"},
        ]);
        let old_population = json!([
            {"uid": "TS-OLD-1", "calling_points": cp},
            {"uid": "TS-OLD-2", "calling_points": cp},
        ]);
        for (line, population) in [(NEW, &new_population), (OLD, &old_population)] {
            queries::upsert_schedule_line_population(
                &pool,
                line,
                service_date,
                &population.to_string(),
            )
            .await
            .unwrap();
        }
        let router = || test_router(test_app(pool.clone(), vec![]));
        let uids = |body: &Value| -> Vec<String> {
            body.as_array()
                .expect("array body")
                .iter()
                .map(|e| e["uid"].as_str().unwrap().to_string())
                .collect()
        };

        // Default: unchanged -- every entry, no header.
        let (status, header, body) =
            get_with_scope_header(router(), &format!("/public/lines/{NEW}/trains?date={date}"))
                .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(header, None);
        assert_eq!(uids(&body), ["TS-LINE", "TS-TOUCH", "TS-SHARED"]);

        // The line page's filter.
        let (status, header, body) = get_with_scope_header(
            router(),
            &format!("/public/lines/{NEW}/trains?date={date}&scope=line,shared"),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(header.as_deref(), Some("true"));
        assert_eq!(uids(&body), ["TS-LINE", "TS-SHARED"]);
        let first = &body[0];
        assert_eq!(first["scope"], "line");
        assert_eq!(first["direction"], "down");
        assert_eq!(first["runFirstCrs"], "WAT");
        assert_eq!(first["runLastCrs"], "WEY");
        assert_eq!(
            first["lineDue"],
            json!({"time": "08:00:00", "dayOffset": 0})
        );
        assert!(
            body[1].get("lineDue").is_none(),
            "absent fields are omitted"
        );

        // `all` keeps everything, and says so.
        let (_, header, body) = get_with_scope_header(
            router(),
            &format!("/public/lines/{NEW}/trains?date={date}&scope=all"),
        )
        .await;
        assert_eq!(header.as_deref(), Some("true"));
        assert_eq!(uids(&body).len(), 3);

        // /schedule: the raw entries, filtered.
        let (status, header, body) = get_with_scope_header(
            router(),
            &format!("/public/lines/{NEW}/schedule?date={date}&scope=line"),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(header.as_deref(), Some("true"));
        assert_eq!(body, json!([new_population[0]]));

        // A filter that keeps nothing is an empty list, not a 404.
        queries::upsert_schedule_line_population(
            &pool,
            NEW,
            service_date,
            &json!([new_population[1]]).to_string(),
        )
        .await
        .unwrap();
        let (status, _, body) = get_with_scope_header(
            router(),
            &format!("/public/lines/{NEW}/trains?date={date}&scope=line"),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body, json!([]));

        // A population from before train membership: not filtered, and
        // reported as not applied.
        for route in ["trains", "schedule"] {
            let (status, header, body) = get_with_scope_header(
                router(),
                &format!("/public/lines/{OLD}/{route}?date={date}&scope=line"),
            )
            .await;
            assert_eq!(status, StatusCode::OK, "{route}");
            assert_eq!(header.as_deref(), Some("false"), "{route}");
            assert_eq!(uids(&body), ["TS-OLD-1", "TS-OLD-2"], "{route}");
        }

        let (status, _, _) = get_with_scope_header(
            router(),
            &format!("/public/lines/{NEW}/trains?date={date}&scope=bogus"),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);

        delete_schedule_population_fixture(&pool, NEW).await;
        delete_schedule_population_fixture(&pool, OLD).await;
    }

    /// A calling point for the summary tests: a public call at `tiploc`
    /// (`arr`/`dep` as `HH:MM`), or a pass when both are `None`.
    fn summary_cp(tiploc: &str, arr: Option<&str>, dep: Option<&str>) -> Value {
        let t = |v: Option<&str>| v.map(|t| format!("{t}:00"));
        json!({
            "tiploc": tiploc, "kind": "Intermediate",
            "booked_arrival": t(arr), "booked_departure": t(dep),
            "public_arrival": t(arr), "public_departure": t(dep),
            "is_half_minute_arrival": false, "is_half_minute_departure": false,
            "day_offset": 0,
        })
    }

    /// The summary tests' catalogue line: WAT - WOK - BSK - WEY.
    fn summary_line(id: &str) -> common::LineDefinition {
        let mut line = test_catalogue_line(id, "Summary test line");
        line.stations = ["WAT", "WOK", "BSK", "WEY"]
            .into_iter()
            .map(|crs| common::Station {
                crs: crs.to_string(),
                tiploc: None,
                role: if crs == "WAT" || crs == "WEY" {
                    "terminus"
                } else {
                    "major"
                }
                .to_string(),
                segment: None,
            })
            .collect();
        line
    }

    const SUMMARY_TIPLOCS: [(&str, &str); 5] = [
        ("TSLWAT", "WAT"),
        ("TSLWOK", "WOK"),
        ("TSLBSK", "BSK"),
        ("TSLWEY", "WEY"),
        ("TSLDEP", "XTD"),
    ];

    async fn summary_cleanup(pool: &PgPool, lines: &[&str]) {
        for line in lines {
            delete_schedule_population_fixture(pool, line).await;
        }
        sqlx::query("DELETE FROM trains WHERE train_uid LIKE 'TSUM-%'")
            .execute(pool)
            .await
            .expect("cleanup summary trains");
        sqlx::query("DELETE FROM tiploc_crs WHERE tiploc LIKE 'TSL%'")
            .execute(pool)
            .await
            .expect("cleanup summary crosswalk");
        sqlx::query("DELETE FROM schedule_services WHERE uid LIKE 'TSUM-%'")
            .execute(pool)
            .await
            .expect("cleanup summary schedule_services");
    }

    /// `/trains?view=summary`: line-time window, scope default
    /// `line,shared`, direction filter and counts, on-line stops,
    /// destinations past a depot, `running` at `at`, live status for the
    /// listed trains only, `limit`, the pre-membership fallback, parameter
    /// errors -- and the default response left as it was.
    #[tokio::test]
    #[ignore = "requires a live database; see the plan's Global Constraints for the \
                DATABASE_URL incantation, then run with `cargo test -p api \
                line_trains_summary_view -- --ignored --test-threads=1`"]
    #[expect(clippy::too_many_lines, reason = "one fixture, many assertions on it")]
    async fn line_trains_summary_view() {
        const LINE: &str = "test-line-summary";
        const OLD: &str = "test-line-summary-old";
        let pool = connect().await;
        summary_cleanup(&pool, &[LINE, OLD]).await;
        for (tiploc, crs) in SUMMARY_TIPLOCS {
            sqlx::query(
                "INSERT INTO tiploc_crs (tiploc, crs, station_name, stanox, source_sequence) \
                 VALUES ($1, $2, $1, '00000', 0)",
            )
            .bind(tiploc)
            .bind(crs)
            .execute(&pool)
            .await
            .expect("seed crosswalk");
        }
        let date = "2026-01-05";
        let service_date = chrono::NaiveDate::from_ymd_opt(2026, 1, 5).unwrap();
        let down = |dep: &str, wok: &str, bsk: &str, wey: &str| {
            json!([
                summary_cp("TSLDEP", None, Some(dep)),
                summary_cp("TSLWAT", None, Some(dep)),
                summary_cp("TSLWOK", Some(wok), Some(wok)),
                summary_cp("TSLBSK", None, None),
                summary_cp("TSLBSK", Some(bsk), Some(bsk)),
                summary_cp("TSLWEY", Some(wey), None),
                summary_cp("TSLDEP", None, None),
            ])
        };
        let entry = |uid: &str, scope: &str, dir: &str, due: &str, cps: Value| {
            json!({"uid": uid, "calling_points": cps, "operator_atoc": "SW", "train_status": "P",
                   "scope": scope, "direction": dir, "run_first_crs": "WAT", "run_last_crs": "WEY",
                   "line_due": {"time": format!("{due}:00"), "day_offset": 0}})
        };
        let mut bus = entry(
            "TSUM-BUS",
            "shared",
            "down",
            "08:30",
            down("08:30", "08:55", "09:20", "11:00"),
        );
        bus["train_status"] = json!("B");
        bus["operator_atoc"] = json!("XC");
        let up = json!([
            summary_cp("TSLWEY", None, Some("09:10")),
            summary_cp("TSLWAT", Some("11:40"), None),
        ]);
        let population = json!([
            entry(
                "TSUM-LATE",
                "line",
                "down",
                "12:00",
                down("12:00", "12:25", "12:50", "14:30")
            ),
            entry(
                "TSUM-DOWN",
                "line",
                "down",
                "08:00",
                down("08:00", "08:25", "08:50", "10:30")
            ),
            bus,
            entry(
                "TSUM-TOUCH",
                "touch",
                "down",
                "08:40",
                down("08:40", "09:05", "09:30", "11:10")
            ),
            entry("TSUM-UP", "line", "up", "09:10", up),
            entry(
                "TSUM-EARLY",
                "line",
                "down",
                "06:00",
                down("06:00", "06:25", "06:50", "09:00")
            ),
        ]);
        queries::upsert_schedule_line_population(
            &pool,
            LINE,
            service_date,
            &population.to_string(),
        )
        .await
        .unwrap();
        // Live rows for two trains that get listed, and one (TSUM-LATE)
        // that only the 11:00-13:00 request lists.
        for (uid, delay) in [("TSUM-DOWN", 5), ("TSUM-LATE", 1), ("TSUM-EARLY", 0)] {
            let (trains_id,): (i64,) = sqlx::query_as(
                "INSERT INTO trains (train_uid, service_date, train_id) VALUES ($1, $2, $1) \
                 RETURNING id",
            )
            .bind(uid)
            .bind(service_date)
            .fetch_one(&pool)
            .await
            .expect("seed trains");
            sqlx::query(
                "INSERT INTO train_current_state (trains_id, status, last_reported_location, \
                     delay_minutes, updated_at) VALUES ($1, 'en_route', 'WOK', $2, NOW())",
            )
            .bind(trains_id)
            .bind(delay)
            .execute(&pool)
            .await
            .expect("seed train_current_state");
        }
        // A schedule_services row for TSUM-BUS: its category makes it a
        // replacement bus, which the population's status `B` alone cannot
        // say -- both views must read it from there.
        sqlx::query(
            "INSERT INTO schedule_services (service_date, uid, mode, train_status, \
                 train_category, stp) VALUES ($1, 'TSUM-BUS', 'replacement_bus', 'B', 'BR', 'O')",
        )
        .bind(service_date)
        .execute(&pool)
        .await
        .expect("seed schedule_services");
        let router = || {
            test_router(test_app(
                pool.clone(),
                vec![summary_line(LINE), summary_line(OLD)],
            ))
        };
        let get = |query: &str| {
            let router = router();
            let uri = format!("/public/lines/{LINE}/trains?date={date}&{query}");
            async move { get_with_scope_header(router, &uri).await }
        };
        let uids = |list: &Value| -> Vec<String> {
            list.as_array()
                .expect("array")
                .iter()
                .map(|t| t["uid"].as_str().unwrap().to_string())
                .collect()
        };

        // The window, by line time; touch trains out by default.
        let (status, header, body) = get("view=summary&from=08:00&to=09:00").await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(header.as_deref(), Some("true"));
        assert_eq!(body["scopeApplied"], true);
        assert_eq!(body["scopes"], json!(["line", "shared"]));
        assert_eq!(body["window"], json!({"from": "08:00", "to": "09:00"}));
        assert_eq!(uids(&body["trains"]), ["TSUM-DOWN", "TSUM-BUS"]);
        assert_eq!(
            body["counts"],
            json!({"line": {"down": 1}, "shared": {"down": 1}})
        );
        assert_eq!(body["truncated"], false);
        assert!(body["running"].is_null(), "no `at`, no running list");
        // No `stations` rows here: the CORPUS names (the fixture's TIPLOCs).
        assert_eq!(
            body["stations"],
            json!([
                {"crs": "WAT", "name": "Tslwat", "role": "terminus"},
                {"crs": "WOK", "name": "Tslwok", "role": "major"},
                {"crs": "BSK", "name": "Tslbsk", "role": "major"},
                {"crs": "WEY", "name": "Tslwey", "role": "terminus"},
            ])
        );
        let first = &body["trains"][0];
        assert_eq!(first["operator"], "SW");
        assert_eq!(first["serviceMode"], "train");
        assert_eq!(first["liveTracking"], true);
        assert_eq!(first["scope"], "line");
        assert_eq!(first["direction"], "down");
        assert_eq!(first["lineDue"], json!({"time": "08:00", "dayOffset": 0}));
        // The depot at either end is walked past.
        assert_eq!(first["origin"]["crs"], "WAT");
        assert_eq!(first["destination"]["crs"], "WEY");
        assert_eq!(
            first["onLineStops"],
            json!([
                {"crs": "WAT", "time": "08:00", "dayOffset": 0},
                {"crs": "WOK", "time": "08:25", "dayOffset": 0},
                {"crs": "BSK", "time": "08:50", "dayOffset": 0},
                {"crs": "WEY", "time": "10:30", "dayOffset": 0},
            ])
        );
        assert_eq!(first["live"]["status"], "en_route");
        assert_eq!(first["live"]["delayMinutes"], 5);
        assert_eq!(first["live"]["cancelled"], false);
        assert!(
            first.get("callingPoints").is_none(),
            "no calling points in the summary"
        );
        assert_eq!(body["trains"][1]["serviceMode"], "replacementBus");
        assert_eq!(body["trains"][1]["liveTracking"], false);
        assert!(body["trains"][1]["live"].is_null());

        // Direction filter: the counts still cover both directions.
        let (_, _, body) = get("view=summary&from=08:00&to=10:00&direction=up").await;
        assert_eq!(uids(&body["trains"]), ["TSUM-UP"]);
        assert_eq!(
            body["counts"],
            json!({"line": {"down": 1, "up": 1}, "shared": {"down": 1}})
        );
        assert_eq!(body["trains"][0]["destination"]["crs"], "WAT");

        // `at`: TSUM-EARLY (due 06:00, at WEY 09:00) is running at 08:15
        // although it is outside the window; TSUM-DOWN is in both.
        let (_, _, body) = get("view=summary&from=08:00&to=09:00&at=08:15").await;
        assert_eq!(uids(&body["running"]), ["TSUM-EARLY", "TSUM-DOWN"]);
        assert_eq!(body["at"], "08:15");
        assert_eq!(body["running"][0]["live"]["status"], "en_route");
        assert!(
            !body.to_string().contains("TSUM-LATE"),
            "a train outside the window and not running is not in the body"
        );

        // Scope, limit, a wrapped window.
        let (_, _, body) = get("view=summary&scope=all&from=08:00&to=09:00&limit=2").await;
        assert_eq!(uids(&body["trains"]), ["TSUM-DOWN", "TSUM-BUS"]);
        assert_eq!(body["truncated"], true);
        assert_eq!(body["counts"]["touch"], json!({"down": 1}));
        let (_, _, body) = get("view=summary&from=11:00&to=13:00").await;
        assert_eq!(uids(&body["trains"]), ["TSUM-LATE"]);
        assert_eq!(body["trains"][0]["live"]["delayMinutes"], 1);
        let (_, _, body) = get("view=summary&from=23:00&to=01:00").await;
        assert_eq!(body["window"], json!({"from": "23:00", "to": "25:00"}));
        assert_eq!(uids(&body["trains"]), Vec::<String>::new());

        // Without a window: everything in scope, by line time.
        let (_, _, body) = get("view=summary").await;
        assert_eq!(
            uids(&body["trains"]),
            [
                "TSUM-EARLY",
                "TSUM-DOWN",
                "TSUM-BUS",
                "TSUM-UP",
                "TSUM-LATE"
            ]
        );

        // Parameter errors.
        for bad in [
            "view=bogus",
            "view=summary&from=25:99",
            "view=summary&direction=north",
            "view=summary&limit=0",
            "view=summary&at=7",
            "view=summary&scope=nope",
        ] {
            let (status, _, _) = get(bad).await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "{bad}");
        }

        // The default response is unchanged: a bare array of every entry,
        // calling points included, the summary parameters ignored.
        let (status, header, body) = get("from=08:00&to=09:00&direction=up").await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(header, None);
        let entries = body.as_array().expect("the default body is an array");
        assert_eq!(entries.len(), 6);
        assert_eq!(entries[1]["uid"], "TSUM-DOWN");
        assert_eq!(entries[1]["callingPoints"], population[1]["calling_points"]);
        assert_eq!(entries[1]["liveStatus"]["delayMinutes"], 5);
        assert_eq!(entries[1]["serviceMode"], "train");
        assert_eq!(entries[2]["uid"], "TSUM-BUS");
        assert_eq!(entries[2]["serviceMode"], "replacementBus");
        assert_eq!(entries[2]["liveTracking"], false);

        // A population from before train membership: nothing filtered,
        // `lineDue` worked out from the calling points.
        let old = json!([
            {"uid": "TSUM-OLD", "calling_points": down("07:00", "07:25", "07:50", "09:30")},
        ]);
        queries::upsert_schedule_line_population(&pool, OLD, service_date, &old.to_string())
            .await
            .unwrap();
        let (status, header, body) = get_with_scope_header(
            router(),
            &format!("/public/lines/{OLD}/trains?date={date}&view=summary&from=06:30&to=07:30"),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(header.as_deref(), Some("false"));
        assert_eq!(body["scopeApplied"], false);
        assert_eq!(uids(&body["trains"]), ["TSUM-OLD"]);
        assert_eq!(
            body["trains"][0]["lineDue"],
            json!({"time": "07:00", "dayOffset": 0})
        );
        assert!(body["trains"][0]["scope"].is_null());

        // No population: the route's 404.
        let (status, _, _) = get_with_scope_header(
            router(),
            &format!("/public/lines/{LINE}/trains?date=2026-01-06&view=summary"),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);

        summary_cleanup(&pool, &[LINE, OLD]).await;
    }

    /// Issues `GET /public/lines/{id}/trains`, with an optional `?date=`
    /// query string. Mirrors `get_line_schedule`'s own request-building.
    async fn get_line_trains(
        router: axum::Router,
        id: &str,
        date: Option<&str>,
    ) -> (StatusCode, Value) {
        let uri = match date {
            Some(date) => format!("/public/lines/{id}/trains?date={date}"),
            None => format!("/public/lines/{id}/trains"),
        };
        let request = Request::builder()
            .uri(uri)
            .body(Body::empty())
            .expect("build request");
        let response = router.oneshot(request).await.expect("oneshot request");
        let status = response.status();
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .expect("read body");
        let value = serde_json::from_slice(&bytes).unwrap_or_else(|_| {
            Value::String(String::from_utf8(bytes.to_vec()).expect("body is valid utf8"))
        });
        (status, value)
    }

    #[tokio::test]
    #[ignore = "requires a live database; see the plan's Global Constraints for the \
                DATABASE_URL incantation, then run with `cargo test -p api \
                trains_no_row_for_the_line_and_date_is_404_naming_both -- --ignored --test-threads=1`"]
    async fn trains_no_row_for_the_line_and_date_is_404_naming_both() {
        let pool = connect().await;
        delete_schedule_population_fixture(&pool, "test-trains-3-missing").await;

        let router = test_router(test_app(pool.clone(), vec![]));
        let (status, body) = get_line_trains(router, "test-trains-3-missing", None).await;

        assert_eq!(status, StatusCode::NOT_FOUND);
        let body = body
            .as_str()
            .expect("404 body is a plain string")
            .to_string();
        assert!(body.contains("test-trains-3-missing"), "body: {body}");
    }

    #[tokio::test]
    #[ignore = "requires a live database; see the plan's Global Constraints for the \
                DATABASE_URL incantation, then run with `cargo test -p api \
                trains_a_population_with_no_trains_rows_returns_every_entry_with_null_live_status \
                -- --ignored --test-threads=1`"]
    async fn trains_a_population_with_no_trains_rows_returns_every_entry_with_null_live_status() {
        let pool = connect().await;
        delete_schedule_population_fixture(&pool, "test-trains-3-no-live").await;
        sqlx::query("DELETE FROM trains WHERE train_uid IN ('TEST-TRAINS-3-A', 'TEST-TRAINS-3-B')")
            .execute(&pool)
            .await
            .ok();

        let today = crate::routes::london_today();
        let population = serde_json::json!([
            {"uid": "TEST-TRAINS-3-A", "calling_points": [{"tiploc": "PADTON", "kind": "Origin", "booked_arrival": null, "booked_departure": "08:15:00", "is_half_minute_arrival": false, "is_half_minute_departure": false}]},
            {"uid": "TEST-TRAINS-3-B", "calling_points": []},
        ]);
        sqlx::query(
            "INSERT INTO schedule_line_population (line_id, service_date, population) \
             VALUES ($1, $2, $3)",
        )
        .bind("test-trains-3-no-live")
        .bind(today)
        .bind(&population)
        .execute(&pool)
        .await
        .expect("seed fixture population row");

        let router = test_router(test_app(pool.clone(), vec![]));
        let (status, body) = get_line_trains(router, "test-trains-3-no-live", None).await;

        assert_eq!(status, StatusCode::OK);
        let entries = body.as_array().expect("body is a JSON array");
        assert_eq!(entries.len(), 2);
        for entry in entries {
            assert!(entry["liveStatus"].is_null(), "entry: {entry:?}");
        }
        assert_eq!(entries[0]["uid"], "TEST-TRAINS-3-A");
        assert_eq!(
            entries[0]["callingPoints"], population[0]["calling_points"],
            "callingPoints must be the raw population entry, unchanged"
        );

        delete_schedule_population_fixture(&pool, "test-trains-3-no-live").await;
    }

    #[tokio::test]
    #[ignore = "requires a live database; see the plan's Global Constraints for the \
                DATABASE_URL incantation, then run with `cargo test -p api \
                trains_a_uid_with_an_existing_trains_row_gets_its_live_status_attached \
                -- --ignored --test-threads=1`"]
    async fn trains_a_uid_with_an_existing_trains_row_gets_its_live_status_attached() {
        let pool = connect().await;
        delete_schedule_population_fixture(&pool, "test-trains-3-live").await;
        sqlx::query("DELETE FROM trains WHERE train_uid = 'TEST-TRAINS-3-LIVE'")
            .execute(&pool)
            .await
            .ok();

        let today = crate::routes::london_today();
        let population = serde_json::json!([
            {"uid": "TEST-TRAINS-3-LIVE", "calling_points": []},
        ]);
        sqlx::query(
            "INSERT INTO schedule_line_population (line_id, service_date, population) \
             VALUES ($1, $2, $3)",
        )
        .bind("test-trains-3-live")
        .bind(today)
        .bind(&population)
        .execute(&pool)
        .await
        .expect("seed fixture population row");

        let trains_id: (i64,) = sqlx::query_as(
            "INSERT INTO trains (train_uid, service_date, train_id) \
             VALUES ($1, $2, $3) RETURNING id",
        )
        .bind("TEST-TRAINS-3-LIVE")
        .bind(today)
        .bind("1B22")
        .fetch_one(&pool)
        .await
        .expect("seed fixture trains row");
        sqlx::query(
            "INSERT INTO train_current_state \
                (trains_id, status, last_reported_location, delay_minutes, updated_at) \
             VALUES ($1, 'en_route', 'Reading', 5, NOW())",
        )
        .bind(trains_id.0)
        .execute(&pool)
        .await
        .expect("seed fixture train_current_state row");

        let router = test_router(test_app(pool.clone(), vec![]));
        let (status, body) = get_line_trains(router, "test-trains-3-live", None).await;

        assert_eq!(status, StatusCode::OK);
        let entries = body.as_array().expect("body is a JSON array");
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0]["uid"], "TEST-TRAINS-3-LIVE");
        assert_eq!(entries[0]["liveStatus"]["trainId"], "1B22");
        assert_eq!(entries[0]["liveStatus"]["status"], "en_route");
        assert_eq!(entries[0]["liveStatus"]["lastReportedLocation"], "Reading");
        assert_eq!(entries[0]["liveStatus"]["delayMinutes"], 5);

        sqlx::query("DELETE FROM trains WHERE id = $1")
            .bind(trains_id.0)
            .execute(&pool)
            .await
            .ok();
        delete_schedule_population_fixture(&pool, "test-trains-3-live").await;
    }

    #[tokio::test]
    #[ignore = "requires a live database; see the plan's Global Constraints for the \
                DATABASE_URL incantation, then run with `cargo test -p api \
                trains_uses_london_local_today_not_bare_utc -- --ignored --test-threads=1`"]
    async fn trains_uses_london_local_today_not_bare_utc() {
        // Same regression as `schedule_uses_london_local_today_not_bare_utc`
        // above, for `get_line_trains`'s own independent
        // `chrono::Utc::now().date_naive()` call.
        let pool = connect().await;
        delete_schedule_population_fixture(&pool, "test-trains-3-utc-gap").await;

        let utc_today = chrono::Utc::now().date_naive();
        let london_today = crate::routes::london_today();

        if utc_today == london_today {
            // Outside the UTC/London date-boundary gap right now -- see
            // `routes::departures::tests::schedule_departures_uses_london_local_today_not_bare_utc`
            // for the identical, established skip pattern. True no-op, not
            // lost coverage.
            return;
        }

        sqlx::query(
            "INSERT INTO schedule_line_population (line_id, service_date, population) \
             VALUES ($1, $2, '[]')",
        )
        .bind("test-trains-3-utc-gap")
        .bind(utc_today)
        .execute(&pool)
        .await
        .expect("seed a bare-UTC-dated fixture row");

        let router = test_router(test_app(pool.clone(), vec![]));
        let (status, _) = get_line_trains(router, "test-trains-3-utc-gap", None).await;

        assert_eq!(
            status,
            StatusCode::NOT_FOUND,
            "a row keyed by bare UTC \"today\" must not satisfy a London-local \"today\" \
             lookup during the UTC/London date gap; if this fails, the route has regressed \
             to `Utc::now().date_naive()`"
        );

        delete_schedule_population_fixture(&pool, "test-trains-3-utc-gap").await;
    }

    /// Regression test for the `ScheduleRouteEndpoints` half of the shared
    /// `queries::is_bookable_crs` filter -- see that function's own doc
    /// comment. `VICTRCR` resolves to the X-prefixed pseudo-CRS `XVR` via
    /// the `tiploc_crs` crosswalk (the same real fixture
    /// `find_schedule_match_blanks_an_x_prefixed_pseudo_crs_destination`,
    /// in `data::schedule_matching`, uses). Before this fix,
    /// `get_line_trains`'s `crs_of` closure resolved `tiploc_to_crs`
    /// unfiltered, so a population entry terminating at `VICTRCR` would
    /// have rendered `scheduleDestinationCrs: "XVR"` on the line's "Trains
    /// running today" panel, as if it were a real station.
    #[tokio::test]
    #[ignore = "requires a live database; see the plan's Global Constraints for the \
                DATABASE_URL incantation, then run with `cargo test -p api \
                trains_blanks_an_x_prefixed_pseudo_crs_schedule_destination -- --ignored --test-threads=1`"]
    async fn trains_blanks_an_x_prefixed_pseudo_crs_schedule_destination() {
        let pool = connect().await;
        delete_schedule_population_fixture(&pool, "test-trains-3-xvr").await;
        sqlx::query("DELETE FROM trains WHERE train_uid = 'TEST-TRAINS-3-XVR'")
            .execute(&pool)
            .await
            .ok();
        sqlx::query(
            "INSERT INTO tiploc_crs (tiploc, crs, station_name, stanox, source_sequence) \
             VALUES ('VICTRCR', 'XVR', 'VICTORIA C.S.', 'TEST-VICTRCR2-STANOX', 1) \
             ON CONFLICT (tiploc) DO UPDATE SET crs = EXCLUDED.crs",
        )
        .execute(&pool)
        .await
        .expect("seed tiploc_crs");

        let today = crate::routes::london_today();
        let population = serde_json::json!([{
            "uid": "TEST-TRAINS-3-XVR",
            "calling_points": [
                {"tiploc": "ECSORIG", "kind": "Origin", "booked_arrival": null, "booked_departure": "23:10:00", "is_half_minute_arrival": false, "is_half_minute_departure": false},
                {"tiploc": "VICTRCR", "kind": "Terminate", "booked_arrival": "23:40:00", "booked_departure": null, "is_half_minute_arrival": false, "is_half_minute_departure": false},
            ],
        }]);
        sqlx::query(
            "INSERT INTO schedule_line_population (line_id, service_date, population) \
             VALUES ($1, $2, $3)",
        )
        .bind("test-trains-3-xvr")
        .bind(today)
        .bind(&population)
        .execute(&pool)
        .await
        .expect("seed fixture population row");

        let router = test_router(test_app(pool.clone(), vec![]));
        let (status, body) = get_line_trains(router, "test-trains-3-xvr", None).await;

        assert_eq!(status, StatusCode::OK);
        let entries = body.as_array().expect("body is a JSON array");
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0]["uid"], "TEST-TRAINS-3-XVR");
        assert!(
            entries[0]["scheduleDestinationCrs"].is_null(),
            "VICTRCR resolves to the X-prefixed pseudo-CRS XVR, which must blank to null \
             rather than render as a real station's code: entry: {:?}",
            entries[0]
        );
        assert!(entries[0]["scheduleDestinationName"].is_null());

        sqlx::query("DELETE FROM tiploc_crs WHERE tiploc = 'VICTRCR'")
            .execute(&pool)
            .await
            .ok();
        delete_schedule_population_fixture(&pool, "test-trains-3-xvr").await;
    }

    /// The mirror of the test directly above: a genuine, non-X-prefixed
    /// schedule destination must still resolve normally through the same
    /// `get_line_trains` route -- `queries::is_bookable_crs` only excludes
    /// the `X`-prefixed convention, never a real station code.
    #[tokio::test]
    #[ignore = "requires a live database; see the plan's Global Constraints for the \
                DATABASE_URL incantation, then run with `cargo test -p api \
                trains_keeps_a_genuine_non_x_crs_schedule_destination -- --ignored --test-threads=1`"]
    async fn trains_keeps_a_genuine_non_x_crs_schedule_destination() {
        let pool = connect().await;
        delete_schedule_population_fixture(&pool, "test-trains-3-real-dest").await;
        sqlx::query("DELETE FROM trains WHERE train_uid = 'TEST-TRAINS-3-REALDEST'")
            .execute(&pool)
            .await
            .ok();
        sqlx::query(
            "INSERT INTO stanox_crs (stanox, crs, tiploc, station_name, source_sequence) \
             VALUES ('TEST-TRAINS3-BSK-STANOX', 'BSK', 'BSKDEST', 'BASINGSTOKE', 1) \
             ON CONFLICT (stanox) DO UPDATE SET crs = EXCLUDED.crs",
        )
        .execute(&pool)
        .await
        .expect("seed stanox_crs");

        let today = crate::routes::london_today();
        let population = serde_json::json!([{
            "uid": "TEST-TRAINS-3-REALDEST",
            "calling_points": [
                {"tiploc": "PADTON", "kind": "Origin", "booked_arrival": null, "booked_departure": "12:00:00", "is_half_minute_arrival": false, "is_half_minute_departure": false},
                {"tiploc": "BSKDEST", "kind": "Terminate", "booked_arrival": "12:30:00", "booked_departure": null, "is_half_minute_arrival": false, "is_half_minute_departure": false},
            ],
        }]);
        sqlx::query(
            "INSERT INTO schedule_line_population (line_id, service_date, population) \
             VALUES ($1, $2, $3)",
        )
        .bind("test-trains-3-real-dest")
        .bind(today)
        .bind(&population)
        .execute(&pool)
        .await
        .expect("seed fixture population row");

        let router = test_router(test_app(pool.clone(), vec![]));
        let (status, body) = get_line_trains(router, "test-trains-3-real-dest", None).await;

        assert_eq!(status, StatusCode::OK);
        let entries = body.as_array().expect("body is a JSON array");
        assert_eq!(entries.len(), 1);
        assert_eq!(
            entries[0]["scheduleDestinationCrs"], "BSK",
            "a genuine, non-X-prefixed destination CRS must still resolve: entry: {:?}",
            entries[0]
        );

        sqlx::query("DELETE FROM stanox_crs WHERE stanox = 'TEST-TRAINS3-BSK-STANOX'")
            .execute(&pool)
            .await
            .ok();
        delete_schedule_population_fixture(&pool, "test-trains-3-real-dest").await;
    }
}
