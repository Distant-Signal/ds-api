//! "Track this journey again" and "Move this journey" (`data::journey_repeat`).
//!
//! | Route | What |
//! |---|---|
//! | `GET /Journeys/{id}/repeat?date=&time=&basis=` | The same route planned on `date` from `time`, preferring the same trains. Saves nothing |
//! | `POST /Journeys/{id}/move` | Replaces every leg of a journey that hasn't started |
//!
//! `GET .../repeat` is for the owner and, with a session, anyone the
//! journey is shared with in a group (`journey_readable_by`); a share-link
//! visitor has no session for it. A delegated caller (`journeys:read`,
//! `DELEGATED_ROUTES`) reads its own journeys only. It runs the planner,
//! so it shares `/Trips/plan`'s rate-limit budget and a user's planning
//! slot (`ReplanSlot::Request`: a 503 when every slot is busy), never the
//! plan sweep's. Tracking again saves through `POST /Journeys/itinerary`.
//!
//! `POST .../move` is cookie-only and owner-only (404 otherwise), and not a
//! delegated route: like every other change to a journey's legs, it is
//! `journey_replace::replace` (D-8). The page previews it with
//! `GET .../repeat?basis=current`.

use axum::Json;
use axum::extract::{Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use chrono::{DateTime, NaiveDate, NaiveTime, Timelike, Utc};
use serde::{Deserialize, Serialize};

use crate::app::{App, Router};
use crate::auth::AuthenticatedUser;
use crate::auth::delegated::{DelegatedOrSessionUser, ReadScope};
use crate::data::journey_repeat::{self, Attempt, Basis, MissingReason, Unsupported};
use crate::data::journey_replace::{self, Replacement};
use crate::data::journey_revisions::{Reason, RevisionMeta};
use crate::data::regular_journeys::{self, PlanOptions, UsualItinerary};
use crate::data::regular_plan::{self, ChoiceReason, PlanOption};
use crate::data::trip_planning_itinerary::TimeBound;
use crate::data::{journey_breaks, journeys, transit_planning};
use crate::routes::journey_itinerary::RouteError;
use crate::routes::journey_ref::JourneyId;
use crate::routes::journey_replan::{internal, now_utc, replaced_response, require_owner};
use crate::routes::regular_plan::{self as regular_plan_routes, Ways};
use crate::routes::trips::{MAX_VIAS, ReplanQuery, ReplanSlot};

pub fn router() -> Router {
    Router::new()
        .route(
            "/Journeys/{journey_id}/repeat",
            axum::routing::get(get_repeat),
        )
        .route(
            "/Journeys/{journey_id}/move",
            axum::routing::post(post_move),
        )
}

fn not_found() -> RouteError {
    RouteError::coded(
        StatusCode::NOT_FOUND,
        "not_found",
        "no journey with that id",
    )
}

fn bad_request(message: &'static str) -> RouteError {
    RouteError::coded(StatusCode::BAD_REQUEST, "bad_request", message)
}

/// `GET /Journeys/{id}/repeat`'s query.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct RepeatParams {
    /// `YYYY-MM-DD`, today or later; default today if the first ride's
    /// time is still ahead today, else tomorrow.
    #[serde(default)]
    date: Option<NaiveDate>,
    /// `HH:MM` London, when to leave; default the first ride's own time (a
    /// train's booked one).
    #[serde(default)]
    time: Option<String>,
    /// `booked` (default: revision 1) or `current` (the plan as it stands,
    /// the owner's only: what a move previews).
    #[serde(default)]
    basis: Option<String>,
}

/// What `GET /Journeys/{id}/repeat` found.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, ts_rs::TS)]
#[serde(rename_all = "snake_case")]
#[ts(rename = "JourneyRepeatStatus")]
pub(crate) enum RepeatStatus {
    /// A choice, and maybe alternatives.
    Planned,
    /// No timetable for the date, or for one of the journey's rides on it
    /// (`missing` says which, and why).
    Pending,
    /// Nothing suitable: no way there, or, with a Tube, DLR or tram ride,
    /// none that leaves before the night ends. Those that leave after it
    /// are in `alternatives`, for a client to show.
    NoService,
    /// The journey can't be planned again (`unsupported` says why).
    Unsupported,
}

/// A timetable a `pending` answer waits for.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, ts_rs::TS)]
#[serde(rename_all = "camelCase")]
pub(crate) struct MissingTimetable {
    /// The Tube, DLR or tram network, as a leg's `transitNetwork`; `null`
    /// for trains.
    network: Option<String>,
    /// `not_out_yet` (an earlier date may do), `ended` (its last day has
    /// gone, so no date will) or `absent` (there is none, or it has nothing
    /// on that day).
    reason: MissingReason,
}

/// What was searched, for a search of one's own (`GET /Trips/plan`) without the
/// limit on changes.
#[derive(Debug, Clone, Serialize, ts_rs::TS)]
#[serde(rename_all = "camelCase")]
#[ts(rename = "JourneyRepeatSearch")]
pub(crate) struct RepeatSearch {
    /// Where the plan read starts and ends, as `origin` and `destination` take
    /// it: a CRS, or a Tube, DLR or tram station's code.
    origin: String,
    destination: String,
    /// The regular journey's `planOptions`, without `maxChanges` and `transit`.
    /// Only for the journey's owner in the web app: a connected app gets `null`,
    /// as when there are none.
    plan_options: Option<PlanOptions>,
}

/// `GET /Journeys/{id}/repeat`'s body.
#[derive(Debug, Clone, Serialize, ts_rs::TS)]
#[serde(rename_all = "camelCase")]
#[ts(rename = "JourneyRepeatResponse")]
pub(crate) struct RepeatResponse {
    status: RepeatStatus,
    /// Why, when `status` is `unsupported`.
    unsupported: Option<Unsupported>,
    /// The day and London time planned (the defaults when not asked for).
    date: NaiveDate,
    /// `HH:MM`.
    time: String,
    /// The first ride's London time in the plan read, `HH:MM`: the first
    /// train's booked one, or the planned one of a Tube, DLR or tram ride
    /// before it. `null` when unsupported.
    original_time: Option<String>,
    /// As a regular plan's: `usual` (the same trains), `same_operator` or
    /// `best`, which is also what a journey with no train gets.
    reason: Option<ChoiceReason>,
    /// Ready to save: train legs as `POST /Journeys/itinerary` takes them
    /// (`trainUid`, `serviceDate`, `originCrs`, `destinationCrs`), the
    /// Tube, DLR and tram rides and walks between them, and the untracked
    /// legs before and after, moved with them.
    choice: Option<PlanOption>,
    /// Other ways there: first the other route's best, or the one that arrives
    /// first, then the rest by departure. When `status` is `no_service`, or
    /// `pending` for a ride between two trains, there is no `choice` but these
    /// may still be ways that leave after the night ends: show them.
    alternatives: Vec<PlanOption>,
    /// The stations the plan went via (the original changes); empty when
    /// it was planned without them.
    via: Vec<String>,
    /// When `status` is `pending`, the timetables that don't have the day:
    /// the trains' first, then each network's. Empty otherwise, or when they
    /// couldn't be told.
    missing: Vec<MissingTimetable>,
    /// The most changes a way there may have, when that left out a faster one
    /// than `choice`, or than the first of the `alternatives` without one:
    /// `maxChanges` in the regular journey's `planOptions`, or more when this
    /// journey or a usual itinerary for the day has. With `no_service` and no
    /// `alternatives`, every way that can still be caught has more. `null` when
    /// it left out none.
    change_limit: Option<u32>,
    /// `null` when `unsupported`.
    search: Option<RepeatSearch>,
}

fn hh_mm(time: NaiveTime) -> String {
    format!("{:02}:{:02}", time.hour(), time.minute())
}

type StoredJson = Option<sqlx::types::Json<serde_json::Value>>;

/// The plan options of the regular journey a journey was made from.
async fn template_options(app: &App, journey_id: i64) -> Result<PlanOptions, RouteError> {
    let row: Option<(StoredJson,)> = sqlx::query_as(
        "SELECT jt.plan_options FROM journeys j \
         JOIN journey_templates jt ON jt.id = j.source_template_id AND jt.user_id = j.user_id \
         WHERE j.id = $1",
    )
    .bind(journey_id)
    .fetch_optional(&app.database)
    .await
    .map_err(|err| internal("read regular journey")(err.into()))?;
    Ok(row
        .and_then(|(options,)| regular_journeys::decode_stored(options))
        .unwrap_or_default())
}

/// The changes of the usual itineraries the plan sweep has for `date` of the
/// regular journey a journey was made from: that weekday's own and the regular
/// journey's.
async fn usual_changes(
    app: &App,
    journey_id: i64,
    date: NaiveDate,
) -> Result<Vec<u32>, RouteError> {
    let row: Option<(StoredJson, StoredJson)> = sqlx::query_as(
        "SELECT o.usual_itinerary, jt.usual_itinerary FROM journeys j \
         JOIN journey_templates jt ON jt.id = j.source_template_id AND jt.user_id = j.user_id \
         LEFT JOIN journey_template_day_overrides o \
                ON o.template_id = jt.id AND o.weekday = EXTRACT(ISODOW FROM $2::date)::smallint \
         WHERE j.id = $1",
    )
    .bind(journey_id)
    .bind(date)
    .fetch_optional(&app.database)
    .await
    .map_err(|err| internal("read usual itineraries")(err.into()))?;
    let (day, template) = row.unwrap_or_default();
    Ok([day, template]
        .into_iter()
        .filter_map(regular_journeys::decode_stored::<UsualItinerary>)
        .map(|usual| usual.change_count())
        .collect())
}

fn unsupported(
    why: Unsupported,
    date: Option<NaiveDate>,
    time: Option<NaiveTime>,
    now: DateTime<Utc>,
) -> RepeatResponse {
    let time = time.unwrap_or_default();
    RepeatResponse {
        status: RepeatStatus::Unsupported,
        unsupported: Some(why),
        date: date.unwrap_or_else(|| journey_repeat::default_date(time, now)),
        time: hh_mm(time),
        original_time: None,
        reason: None,
        choice: None,
        alternatives: Vec::new(),
        via: Vec::new(),
        missing: Vec::new(),
        change_limit: None,
        search: None,
    }
}

/// The search's ends: `shape`'s, with a transit stop's station node in the
/// place of its id, and the networks of those. `None` when a stop isn't in
/// a timetable of the planner's.
async fn planned_ends(
    app: &App,
    shape: &journey_repeat::Shape,
) -> Result<Option<(String, String, Vec<String>)>, RouteError> {
    let enabled = transit_planning::enabled_networks();
    let mut networks = Vec::new();
    let mut ends = [shape.origin.clone(), shape.destination.clone()];
    for end in &mut ends {
        if !transit_planning::looks_like_naptan(end) {
            continue;
        }
        let Some((network, station)) = transit_planning::find_station(&app.database, &enabled, end)
            .await
            .map_err(internal("read the transit stops"))?
        else {
            return Ok(None);
        };
        networks.push(network);
        *end = station;
    }
    let [origin, destination] = ends;
    Ok(Some((origin, destination, networks)))
}

/// The timetables that don't have `date`: the trains', then those of the
/// `networks` in the planner (one switched off isn't coming). Empty when one
/// can't be read: it only explains an answer that stands without it.
async fn missing_timetables(
    app: &App,
    date: NaiveDate,
    today: NaiveDate,
    networks: &[String],
) -> Vec<MissingTimetable> {
    read_missing_timetables(&app.database, date, today, networks)
        .await
        .unwrap_or_else(|err| {
            tracing::warn!(error = ?err, %date, "repeat: couldn't tell which timetable is missing");
            Vec::new()
        })
}

async fn read_missing_timetables(
    pool: &sqlx::PgPool,
    date: NaiveDate,
    today: NaiveDate,
    networks: &[String],
) -> anyhow::Result<Vec<MissingTimetable>> {
    let mut missing = Vec::new();
    let mut add = |network: Option<&String>, last: Option<NaiveDate>| {
        missing.push(MissingTimetable {
            network: network.cloned(),
            reason: journey_repeat::missing_reason(last, date, today),
        });
    };
    if !crate::data::queries::schedule_destination_departures_published_for(pool, date).await? {
        let range = crate::data::queries::schedule_destination_departures_date_range(pool).await?;
        add(None, range.map(|(_, last)| last));
    }
    let enabled = transit_planning::enabled_networks();
    for network in networks.iter().filter(|network| enabled.contains(network)) {
        if !transit_planning::network_covers(pool, network, date).await? {
            let last = transit_planning::last_service_day(pool, network).await?;
            add(Some(network), last);
        }
    }
    Ok(missing)
}

/// The ways there from `query`'s target on its date (as `departures`), and
/// the service date their minutes count from. A journey with a ride
/// (`near` is for it only: `transit_departures`) in the small hours is also
/// one of the night before's service date: its last Tubes and trains are
/// still running, so that date is searched past its midnight together with
/// `query`'s own, unless it has no timetable.
async fn ways_there(
    app: &App,
    query: ReplanQuery,
    near: Option<ReplanQuery>,
) -> Result<Option<(NaiveDate, Ways)>, (StatusCode, String)> {
    let slot = ReplanSlot::Request;
    let date = query.date;
    if !query.transit {
        let found = regular_plan_routes::departures(app, query, slot).await?;
        return Ok(found.map(|found| (date, found)));
    }
    let at_night = query
        .depart_after_min()
        .is_some_and(|from| from < journey_repeat::NIGHT_ENDS_MINUTE);
    if at_night && let Some(before) = date.pred_opt() {
        let from_before = |query: ReplanQuery| query.starting_the_day_before(before);
        let found = regular_plan_routes::transit_departures(
            app,
            from_before(query.clone()),
            near.clone().map(from_before),
            slot,
        )
        .await?;
        if let Some(found) = found {
            return Ok(Some((before, found)));
        }
    }
    let found = regular_plan_routes::transit_departures(app, query, near, slot).await?;
    Ok(found.map(|found| (date, found)))
}

/// `GET /Journeys/{id}/repeat?date=&time=&basis=`: see the module doc.
/// 400 for a date before today or a bad time, 404 for a journey the caller
/// can't read (or, with `basis=current`, doesn't own).
async fn get_repeat(
    State(app): State<App>,
    user: DelegatedOrSessionUser<ReadScope>,
    JourneyId(journey_id): JourneyId,
    Query(params): Query<RepeatParams>,
) -> Response {
    let delegated = user.is_bearer();
    match repeat(&app, &user, journey_id, params).await {
        Ok(body) => Json(body).into_response(),
        Err(err) => err.render(delegated, "bad_request"),
    }
}

#[expect(
    clippy::too_many_lines,
    reason = "linear: read, check, plan via the changes, then without"
)]
async fn repeat(
    app: &App,
    user: &DelegatedOrSessionUser<ReadScope>,
    journey_id: i64,
    params: RepeatParams,
) -> Result<RepeatResponse, RouteError> {
    let basis = match params.basis.as_deref() {
        None | Some("booked") => Basis::Booked,
        Some("current") => Basis::Current,
        Some(_) => return Err(bad_request("basis must be booked or current.")),
    };
    let time = params
        .time
        .as_deref()
        .map(|text| NaiveTime::parse_from_str(text.trim(), "%H:%M"))
        .transpose()
        .map_err(|_| bad_request("time must be HH:MM."))?;
    let owner = journeys::journey_owner(&app.database, journey_id)
        .await
        .map_err(internal("read journey owner"))?
        .ok_or_else(not_found)?;
    let is_owner = owner == user.user_id;
    if (user.is_bearer() || basis == Basis::Current) && !is_owner {
        return Err(not_found());
    }
    if !is_owner
        && !journeys::journey_readable_by(&app.database, journey_id, &user.user_id)
            .await
            .map_err(internal("check journey readability"))?
    {
        return Err(not_found());
    }
    let now = now_utc();
    let today = journey_repeat::london_clock(now).0;
    if params.date.is_some_and(|date| date < today) {
        return Err(bad_request("date must be today or later."));
    }

    let legs = journey_repeat::source_legs(&app.database, journey_id, basis)
        .await
        .map_err(internal("read journey plan"))?;
    let shape = journey_repeat::shape(&legs);
    // What a regular journey asks of its trains says nothing about a day with
    // none.
    let mut options = match &shape {
        Ok(shape) if shape.usual.legs.is_empty() => PlanOptions::default(),
        _ => template_options(app, journey_id).await?,
    };
    // Asked of the search itself: the plan options' own checks are the
    // sweep's, which plans trains only.
    let template_transit = options
        .transit
        .take()
        .is_some_and(|t| t.trim().eq_ignore_ascii_case("true"));
    let shape = if options
        .waypoints
        .as_deref()
        .is_some_and(|w| !w.trim().is_empty())
    {
        Err(Unsupported::Waypoints)
    } else {
        shape
    };
    let mut shape = match shape {
        Ok(shape) => shape,
        Err(why) => return Ok(unsupported(why, params.date, time, now)),
    };
    shape.transit |= template_transit;
    let Some((origin, destination, transit_ends)) = planned_ends(app, &shape).await? else {
        return Ok(unsupported(Unsupported::Transit, params.date, time, now));
    };
    shape.name_platforms(&app.database).await;
    let original = journey_repeat::london_clock(shape.first_departure).1;
    let time = time.unwrap_or(original);
    let date = params
        .date
        .unwrap_or_else(|| journey_repeat::default_date(time, now));
    let mut response = RepeatResponse {
        status: RepeatStatus::Pending,
        unsupported: None,
        date,
        time: hh_mm(time),
        original_time: Some(hh_mm(original)),
        reason: None,
        choice: None,
        alternatives: Vec::new(),
        via: Vec::new(),
        missing: Vec::new(),
        change_limit: None,
        search: Some(RepeatSearch {
            origin: origin.clone(),
            destination: destination.clone(),
            plan_options: Some(PlanOptions {
                max_changes: None,
                ..options.clone()
            })
            .filter(|theirs| is_owner && !user.is_bearer() && *theirs != PlanOptions::default()),
        }),
    };
    if !crate::data::queries::schedule_destination_departures_published_for(&app.database, date)
        .await
        .map_err(internal("read timetable"))?
    {
        response.missing = missing_timetables(app, date, today, &shape.networks).await;
        return Ok(response);
    }

    let change_limit = if options.max_changes.is_some() {
        let mut taken = usual_changes(app, journey_id, date).await?;
        taken.push(shape.change_count);
        options.change_limit(taken)
    } else {
        None
    };
    let target = journey_repeat::london_instant(date, time);
    let usual = journey_repeat::usual_at(&shape.usual, time, original, shape.first_train_after);
    let has_train = !shape.usual.legs.is_empty();
    // From a few minutes early, so the same operator's train a little
    // earlier than it used to be is found.
    let window = if has_train {
        u32::try_from(regular_plan::SAME_OPERATOR_WINDOW_MINUTES).unwrap_or(0)
    } else {
        0
    };
    let clock = time.hour() * 60 + time.minute();
    let minutes = clock.saturating_sub(window);
    // The usual trains, looked for by the time they get there.
    let mut near = shape
        .last_arrival
        .filter(|_| has_train && shape.transit && time == original)
        .and_then(|arrival| u32::try_from((arrival - shape.first_departure).num_minutes()).ok())
        .map(|takes| {
            let options = PlanOptions {
                via: Some(shape.stations[..shape.stations.len().min(MAX_VIAS)].join(",")),
                ..options.clone()
            };
            (TimeBound::ArriveBy(clock + takes + window), options)
        });
    let mut attempts: Vec<(Vec<String>, PlanOptions)> = Vec::new();
    if !shape.vias.is_empty() {
        attempts.push((
            shape.vias.clone(),
            PlanOptions {
                via: Some(shape.vias.join(",")),
                ..options.clone()
            },
        ));
    }
    attempts.push((Vec::new(), options));
    let planned_query = async |time: TimeBound, options: &PlanOptions| {
        crate::routes::trips::regular_plan_query(app, &origin, &destination, date, time, 0, options)
            .await
            .ok()
            .map(|mut query| {
                query.change_limit = change_limit;
                query.transit = shape.transit;
                query.transit_ends.clone_from(&transit_ends);
                query
            })
    };
    let started = std::time::Instant::now();
    let mut best: Option<Attempt> = None;
    // The ways found by attempts that had no choice among them.
    let mut unsuitable: Vec<PlanOption> = Vec::new();
    let mut left_out: Vec<PlanOption> = Vec::new();
    let mut any_within = false;
    for (via, options) in attempts {
        let Some(query) = planned_query(TimeBound::DepartAfter(minutes), &options).await else {
            continue;
        };
        let near = match near.take() {
            Some((by, options)) => planned_query(by, &options).await,
            None => None,
        };
        let (searched, ways) = match ways_there(app, query, near).await {
            Ok(Some(found)) => found,
            // What the first attempt found still stands.
            Ok(None) if best.is_some() => break,
            Err((status, _)) if best.is_some() => {
                tracing::debug!(%status, "repeat: gave up the second attempt, kept the first");
                break;
            }
            Ok(None) => {
                response.missing = missing_timetables(app, date, today, &shape.networks).await;
                return Ok(response);
            }
            Err(err) => return Err(err.into()),
        };
        if !ways.left_out.is_empty() {
            // One that has left counts: the searches after it had the limit.
            let ever = DateTime::<Utc>::MIN_UTC;
            let ways = regular_plan_routes::plan_options(app, &ways.left_out, searched, ever).await;
            left_out.extend(
                ways.into_iter()
                    .map(|way| journey_repeat::with_untracked(&shape, way)),
            );
        }
        let planned =
            regular_plan_routes::plan_options(app, &ways.itineraries, searched, now).await;
        any_within |= !planned.is_empty();
        let Some((choice, reason, alternatives)) =
            journey_repeat::pick(&usual, date, target, shape.transit, &planned)
        else {
            for option in planned {
                journey_repeat::add_way(&mut unsuitable, option);
            }
            continue;
        };
        let whole = |index: usize| journey_repeat::with_untracked(&shape, planned[index].clone());
        let attempt = Attempt {
            reason,
            choice: whole(choice),
            alternatives: alternatives.into_iter().map(whole).collect(),
            via,
        };
        let look_on = attempt.look_on(shape.transit, started.elapsed());
        best = Some(match best {
            Some(best) => best.or_better(attempt),
            None => attempt,
        });
        if !look_on {
            break;
        }
    }
    let Some(best) = best else {
        response.alternatives = journey_repeat::alternatives(date, target, None, &unsuitable)
            .into_iter()
            .map(|index| journey_repeat::with_untracked(&shape, unsuitable[index].clone()))
            .collect();
        let shown = response.alternatives.first();
        response.change_limit =
            change_limit.filter(|_| journey_repeat::limit_matters(&left_out, shown, any_within));
        // A ride between two trains, on a day its network has no timetable
        // for yet. (One at either end was seen by the search.)
        let enabled = transit_planning::enabled_networks();
        let mut networks = shape.networks;
        networks.retain(|network| enabled.contains(network));
        if networks.is_empty()
            || crate::routes::trips::transit_published(app, date, &networks).await?
        {
            response.status = RepeatStatus::NoService;
        } else {
            response.missing = missing_timetables(app, date, today, &networks).await;
        }
        return Ok(response);
    };
    metrics::counter!(
        ds_runtime::metrics::metric_name("api_journey_repeat_total"),
        "reason" => match best.reason {
            ChoiceReason::Usual => "usual",
            ChoiceReason::SameOperator => "same_operator",
            ChoiceReason::Best => "best",
        }
    )
    .increment(1);
    response.status = RepeatStatus::Planned;
    response.reason = Some(best.reason);
    response.change_limit = change_limit
        .filter(|_| journey_repeat::limit_matters(&left_out, Some(&best.choice), any_within));
    response.choice = Some(best.choice);
    response.alternatives = best.alternatives;
    response.via = best.via;
    Ok(response)
}

/// `POST /Journeys/{id}/move`'s body.
#[derive(Debug, Deserialize, Serialize, ts_rs::TS)]
#[ts(rename = "MoveJourneyRequest")]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct MoveBody {
    /// The journey's new legs, each as `POST /Journeys/itinerary` takes
    /// them (a `GET .../repeat?basis=current` option's legs).
    legs: Vec<crate::routes::journey_itinerary::ItineraryLegRequest>,
}

fn started() -> RouteError {
    RouteError::coded(
        StatusCode::CONFLICT,
        "journey_started",
        "This journey has started, so it can't be moved.",
    )
}

/// `POST /Journeys/{id}/move` `{legs}`: replaces every leg of the caller's
/// journey with `legs` (`journey_replace::replace`), which keeps the
/// journey (its id, name, regular journey and revisions). While it is planned in
/// advance revision 1, the booked plan, becomes the new plan; otherwise (one of
/// its trains has live data, or it has had a break) the move is the next
/// revision, and resolves an open break, whose train keeps what happened to it
/// in the plan before. A move to another day is what Delay Repay is measured
/// against from then on (`journey_revisions::is_another_day`). 409 `journey_started` once a leg has left; 404
/// when not the caller's. Answers as `POST .../replace` does
/// (`ReplaceResponse`). A day the regular plan sweep planned is no longer
/// that day: its plan is cleared, and the new legs are the owner's pick,
/// which the sweep never replaces.
///
/// A ride that isn't in the timetable now is saved without its link, as
/// `POST /Journeys/itinerary` does, and named in `timetableNotSaved`.
///
/// Takes an `Idempotency-Key`, as `.../replace` does. A move sent twice
/// without one ends with the same legs, but writes over what was changed
/// in between, and after a break is a second revision whose Undo goes back
/// to the first move.
async fn post_move(
    State(app): State<App>,
    user: AuthenticatedUser,
    JourneyId(journey_id): JourneyId,
    headers: HeaderMap,
    Json(body): Json<MoveBody>,
) -> Response {
    crate::routes::journey_replan::render(
        move_journey(&app, &user.id, journey_id, &headers, body).await,
    )
}

/// Whether one of the journey's legs has left, at `now`. A 404 when the
/// journey was deleted since its owner was checked.
async fn has_started(app: &App, journey_id: i64, now: DateTime<Utc>) -> Result<bool, RouteError> {
    let started_sql = format!(
        "SELECT {} FROM journeys j WHERE j.id = $1",
        regular_journeys::occurrence_started_sql("j", "$2", "$3")
    );
    let started: Option<(bool,)> = sqlx::query_as(&started_sql)
        .bind(journey_id)
        .bind(now)
        .bind(journey_repeat::london_clock(now).0)
        .fetch_optional(&app.database)
        .await
        .map_err(|err| internal("read journey")(err.into()))?;
    let (started,) = started.ok_or_else(not_found)?;
    Ok(started)
}

/// What a move's revision records: what broke, if a break is open.
fn move_meta(open: Option<&journey_breaks::BreakRow>) -> RevisionMeta {
    match open {
        Some(row) => RevisionMeta {
            reason: Reason::Replace,
            cause: Some(row.cause.clone()),
            fault: row.fault.clone(),
            break_id: Some(row.id),
            reverts_to: None,
            moved: true,
            actor: "owner",
        },
        None => RevisionMeta {
            moved: true,
            ..RevisionMeta::user_choice()
        },
    }
}

async fn move_journey(
    app: &App,
    user_id: &str,
    journey_id: i64,
    headers: &HeaderMap,
    body: MoveBody,
) -> Result<Response, RouteError> {
    let idempotency =
        crate::routes::journey_replan::idempotency(headers, &("move", journey_id, &body))?;
    let idempotency = idempotency
        .as_ref()
        .map(|(key, hash)| (key.as_str(), hash.as_str()));
    require_owner(app, journey_id, user_id).await?;
    // Before the other checks: a retry gets the first answer even when the
    // journey has started since. `replace` claims the key and decides.
    if let Some((key, hash)) = idempotency
        && let Some(answer) = journey_replace::replay(&app.database, user_id, key, hash)
            .await
            .map_err(internal("replay move"))?
    {
        return Ok(Json(answer).into_response());
    }
    if body.legs.is_empty()
        || i64::try_from(body.legs.len()).unwrap_or(i64::MAX) > journeys::MAX_LEGS_PER_JOURNEY
    {
        return Err(RouteError::coded(
            StatusCode::BAD_REQUEST,
            "invalid_itinerary",
            format!(
                "Move to between 1 and {} legs.",
                journeys::MAX_LEGS_PER_JOURNEY
            ),
        ));
    }
    let today = crate::routes::london_today();
    let mut valid = Vec::with_capacity(body.legs.len());
    for leg in &body.legs {
        valid.push(crate::routes::journey_itinerary::validate_leg(leg, today)?);
    }
    let now = now_utc();
    if has_started(app, journey_id, now).await? {
        return Err(started());
    }
    crate::routes::journey_itinerary::check_legs_call(app, &mut valid).await?;
    let (resolved, not_saved) =
        crate::routes::journey_itinerary::resolve_legs_or_leave_out(app, &valid).await?;
    let leg_ids: Vec<i64> =
        sqlx::query_scalar("SELECT id FROM journey_legs WHERE journey_id = $1 ORDER BY leg_order")
            .bind(journey_id)
            .fetch_all(&app.database)
            .await
            .map_err(|err| internal("read journey legs")(err.into()))?;
    let (Some(first), Some(last)) = (leg_ids.first(), leg_ids.last()) else {
        return Err(not_found());
    };
    let open = journey_breaks::open_break(&app.database, journey_id)
        .await
        .map_err(internal("read break"))?;
    let broken = open.as_ref().and_then(|row| {
        row.trigger_leg_id
            .zip(journey_breaks::Cause::parse(&row.cause))
    });
    let outcome = journey_replace::replace(
        &app.database,
        &Replacement {
            journey_id,
            user_id,
            from_leg_id: *first,
            through_leg_id: Some(*last),
            legs: &resolved,
            meta: move_meta(open.as_ref()),
            trigger_fate: broken.map_or("not_used", |(_, cause)| cause.trigger_fate()),
            now,
            idempotency,
            freeze: journey_replace::Freeze::Arrived,
            regular: None,
            reopen_break_id: None,
            moved: Some(journey_replace::Move {
                read_leg_ids: &leg_ids,
                not_saved: &not_saved,
                broken_leg_id: broken.map(|(leg_id, _)| leg_id),
            }),
        },
    )
    .await
    .map_err(internal("move journey"))?;
    match outcome {
        journey_replace::Replaced::Travelled | journey_replace::Replaced::MissWindowClosed => {
            return Err(started());
        }
        journey_replace::Replaced::Done { .. } => {
            metrics::counter!(ds_runtime::metrics::metric_name("api_journey_moved_total"))
                .increment(1);
        }
        _ => {}
    }
    replaced_response(outcome)
}

#[cfg(test)]
#[path = "journey_repeat_db_tests.rs"]
mod db_tests;
