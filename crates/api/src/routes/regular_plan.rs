//! `POST /Journeys/{id}/regular-plan/accept` (regular journeys spec
//! 2026-11-06 §6.4): the one-tap pick of a regular journey's day. The plan
//! sweep (`regular_plan_sweep`) stores the choice and up to four
//! alternatives on the occurrence (`GET /Journeys/{id}`'s `regularPlan`);
//! this replaces every leg of the journey with the one picked, as auto mode
//! would, in one transaction (`journey_replace::replace`). The legs it
//! saves are the owner's pick (`manual`), so the sweep never replaces them.
//!
//! Cookie-only and owner-only (another user's journey is a 404), and not a
//! delegated route.
//!
//! It also holds the searches the sweep and "Track this journey again"
//! (`journey_repeat`) share: [`departures`], the next few trains from a
//! target through a given planning slot, and [`plan_options`], those
//! itineraries as the options [`regular_plan::choose`] picks from.

use std::collections::HashMap;

use axum::Json;
use axum::extract::State;
use axum::http::StatusCode;
use axum::response::Response;
use chrono::{DateTime, Duration, Utc};
use serde::{Deserialize, Serialize};

use crate::app::{App, Router};
use crate::auth::AuthenticatedUser;
use crate::data::journey_alternatives;
use crate::data::journey_replace::{self, RegularWrite, Replacement};
use crate::data::journey_revisions::RevisionMeta;
use crate::data::regular_plan::{self, PlanOption, StoredPlan};
use crate::data::trip_planning_itinerary::{PlannedItinerary, PlannedLeg, TimeBound};
use crate::routes::journey_itinerary::RouteError;
use crate::routes::journey_ref::JourneyId;
use crate::routes::journey_replan::{internal, now_utc, render, replaced_response, require_owner};
use crate::routes::trips::{ReplanQuery, ReplanSlot};

pub fn router() -> Router {
    Router::new().route(
        "/Journeys/{journey_id}/regular-plan/accept",
        axum::routing::post(post_accept),
    )
}

/// `POST /Journeys/{id}/regular-plan/accept`'s body.
#[derive(Debug, Deserialize, Serialize, ts_rs::TS)]
#[ts(rename = "RegularPlanAcceptRequest")]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct AcceptBody {
    /// 0: the choice; 1 to 4: the alternatives, in order (up to
    /// `regular_plan::MAX_ALTERNATIVES`, four, since DS-398).
    index: u8,
    /// `regularPlan.plannedAt` as read: a 409 when the plan changed since.
    planned_at: DateTime<Utc>,
}

fn conflict(code: &'static str, message: &'static str) -> RouteError {
    RouteError::coded(StatusCode::CONFLICT, code, message)
}

/// `POST /Journeys/{id}/regular-plan/accept` `{index, plannedAt}`:
/// replaces the journey's legs with option `index` of its regular plan.
/// 404 when the journey isn't the caller's, has no plan with options, or
/// has no such option; 409 `plan_changed` when the plan changed since it
/// was read (or the journey has started or has a break), 409
/// `option_departed` when the option's first leg has left. Answers as
/// `POST .../replan/accept` does (`ReplaceResponse`).
async fn post_accept(
    State(app): State<App>,
    user: AuthenticatedUser,
    JourneyId(journey_id): JourneyId,
    Json(body): Json<AcceptBody>,
) -> Response {
    render(
        async {
            require_owner(&app, journey_id, &user.id).await?;
            let now = now_utc();
            // The options are stored as the page shows them, after these.
            let edits = regular_plan::read_edits(&app.database, journey_id)
                .await
                .map_err(internal("read the day's edits"))?;
            let (plan, status, _, planned_at) =
                regular_plan::read_stored(&app.database, journey_id)
                    .await
                    .map_err(internal("read regular plan"))?;
            let no_plan = || {
                RouteError::coded(
                    StatusCode::NOT_FOUND,
                    "not_found",
                    "This journey has no train to pick; reload the journey.",
                )
            };
            let plan: StoredPlan = plan
                .filter(|_| matches!(status.as_deref(), Some("suggested" | "committed")))
                .ok_or_else(no_plan)?;
            if planned_at != Some(body.planned_at) {
                return Err(conflict(
                    "plan_changed",
                    "This journey's plan changed; reload the journey.",
                ));
            }
            let option = plan
                .option(usize::from(body.index))
                .cloned()
                .ok_or_else(no_plan)?;
            if option.departure < now - Duration::minutes(1) {
                return Err(conflict(
                    "option_departed",
                    "That train has already left; pick another.",
                ));
            }
            let mut trains = HashMap::new();
            for (uid, date) in option.train_key() {
                let id = crate::data::trains::find_or_create_train(&app.database, &uid, date)
                    .await
                    .map_err(internal("find or create train"))?;
                trains.insert((uid, date), id);
            }
            let legs = option.itinerary_legs(&trains).ok_or_else(|| {
                internal("resolve regular plan legs")(anyhow::anyhow!("a train was not resolved"))
            })?;
            let day = regular_plan::read_day(&app.database, journey_id)
                .await
                .map_err(internal("read journey legs"))?;
            let (Some(first), Some(last)) = (day.first(), day.last()) else {
                return Err(no_plan());
            };
            let accepted = StoredPlan {
                accepted_index: Some(body.index),
                ..plan
            };
            let outcome = journey_replace::replace(
                &app.database,
                &Replacement {
                    journey_id,
                    user_id: &user.id,
                    from_leg_id: first.id,
                    through_leg_id: Some(last.id),
                    legs: &legs,
                    meta: RevisionMeta::user_choice(),
                    trigger_fate: "not_used",
                    now,
                    idempotency: None,
                    freeze: journey_replace::Freeze::Arrived,
                    regular: Some(RegularWrite {
                        plan: &accepted,
                        status: "committed",
                        marker: None,
                        read_planned_at: planned_at,
                        read_edits: &edits,
                        sweep: false,
                    }),
                    moved: None,
                    reopen_break_id: None,
                },
            )
            .await
            .map_err(internal("replace legs"))?;
            if matches!(outcome, journey_replace::Replaced::Done { .. }) {
                metrics::counter!(
                    ds_runtime::metrics::metric_name("api_regular_plan_accepted_total"),
                    "index" => match body.index { 0 => "0", 1 => "1", 2 => "2", 3 => "3", _ => "4" }
                )
                .increment(1);
            }
            replaced_response(outcome)
        }
        .await,
    )
}

/// How many trains one target looks at: the first `fastest` search from
/// the target, then each from just after (leave after) or just before
/// (arrive by) the one it found.
pub const SEARCHES: usize = 6;

/// What [`best_ways`], [`departures`] or [`transit_departures`] found.
#[derive(Default)]
pub(crate) struct Ways {
    pub itineraries: Vec<PlannedItinerary>,
    /// The fastest ways there with more changes than the `change_limit`. Once
    /// there is one, the later searches have the limit and add no more.
    pub left_out: Vec<PlannedItinerary>,
}

/// The ways there `query` finds, best first, none with more changes than its
/// `change_limit`. When the fastest has, `query` becomes an `options` search,
/// which has that limit, and stays one. `None` when no timetable is published
/// for the date.
pub(crate) async fn best_ways(
    app: &App,
    query: &mut ReplanQuery,
    slot: ReplanSlot,
) -> Result<Option<Ways>, (StatusCode, String)> {
    let Some(found) = crate::routes::trips::plan_for_journey(app, query, slot).await? else {
        return Ok(None);
    };
    let Some(limit) = query.change_limit else {
        return Ok(Some(Ways {
            itineraries: found,
            left_out: Vec::new(),
        }));
    };
    let (mut found, left_out): (Vec<_>, Vec<_>) =
        found.into_iter().partition(|way| way.change_count <= limit);
    if query.results == "fastest" && !left_out.is_empty() {
        query.results = "options";
        query.max_changes = limit;
        match crate::routes::trips::plan_for_journey(app, query, slot).await? {
            Some(list) => found = list,
            None => return Ok(None),
        }
    }
    found.retain(|way| way.change_count <= limit);
    let by_arrival = matches!(query.time, TimeBound::DepartAfter(_));
    found.sort_by_key(|way| {
        let leaves_late = u32::MAX - way.departure_min;
        if by_arrival {
            (way.arrival_min, leaves_late)
        } else {
            (leaves_late, way.arrival_min)
        }
    });
    Ok(Some(Ways {
        itineraries: found,
        left_out,
    }))
}

/// The next [`SEARCHES`] ways there from `query`'s target, each a
/// `fastest` search ([`best_ways`]) holding `slot` (the plan sweep's own, or a user's for
/// "Track this journey again"), in the order found (later departures for
/// a leave-after target, earlier arrivals for an arrive-by one). `None`
/// when no timetable is published for the date. A user's slot that is
/// busy is the planner's 503.
pub(crate) async fn departures(
    app: &App,
    mut query: ReplanQuery,
    slot: ReplanSlot,
) -> Result<Option<Ways>, (StatusCode, String)> {
    let mut found: Vec<PlannedItinerary> = Vec::new();
    let mut left_out = Vec::new();
    for _ in 0..SEARCHES {
        let ways = match best_ways(app, &mut query, slot).await? {
            Some(ways) => ways,
            None if found.is_empty() => return Ok(None),
            None => break,
        };
        left_out.extend(ways.left_out);
        let Some(first) = ways.itineraries.into_iter().next() else {
            break;
        };
        // The minutes found already include the day offset. A minute
        // after it left, or before it arrived (DS-398: arriving by its own
        // arrival found it again).
        let next = crate::routes::trips::step_clock(query.searched_time(), &first);
        query.day_offset = 0;
        if !found
            .iter()
            .any(|seen| crate::routes::trips::same_journey(seen, &first))
        {
            found.push(first);
        }
        match next {
            Some(time) => query.time = time,
            None => break,
        }
    }
    Ok(Some(Ways {
        itineraries: found,
        left_out,
    }))
}

/// What one search of `query` counts for in [`transit_departures`].
fn cost(query: &ReplanQuery) -> usize {
    1 + usize::from(query.next_date_searched().is_some())
}

/// [`best_ways`], adding the searches it made to `searches`.
async fn counted_ways(
    app: &App,
    query: &mut ReplanQuery,
    slot: ReplanSlot,
    searches: &mut usize,
) -> Result<Option<Ways>, (StatusCode, String)> {
    let asked = query.results;
    let found = best_ways(app, query, slot).await;
    let times = 1 + usize::from(query.results != asked);
    *searches += times * cost(query);
    found
}

/// [`departures`] for a leave-after search that may ride the Tube, the DLR
/// or a tram. A frequent first ride would make every search find the same
/// train again, so when a plan starts with one and has a train, a second
/// search finds the latest departure that arrives as early, and the next
/// one starts after that. Each set of trains is kept once, leaving as late
/// as it was found to.
///
/// `near` is searched first, when given: the usual train's own time, which
/// the first few departures from `query`'s may not reach. What it finds
/// counts only when it leaves no earlier than `query` asks.
///
/// Still at most [`SEARCHES`] searches in all, one over two service dates
/// (`ReplanQuery::across_midnight`) being two, except that the last may have to
/// be made again within the limit on changes.
pub(crate) async fn transit_departures(
    app: &App,
    mut query: ReplanQuery,
    near: Option<ReplanQuery>,
    slot: ReplanSlot,
) -> Result<Option<Ways>, (StatusCode, String)> {
    let mut found: Vec<PlannedItinerary> = Vec::new();
    let mut left_out = Vec::new();
    let mut searches = 0;
    if let Some(mut near) = near {
        match counted_ways(app, &mut near, slot, &mut searches).await {
            Ok(Some(ways)) => {
                let in_time = |way: &PlannedItinerary| match query.searched_time() {
                    TimeBound::DepartAfter(from) => way.departure_min >= from,
                    TimeBound::ArriveBy(_) => false,
                };
                found.extend(ways.itineraries.into_iter().next().filter(in_time));
                left_out.extend(ways.left_out.into_iter().filter(in_time));
            }
            Ok(None) => return Ok(None),
            // A station the timetable no longer knows: only this search
            // needs it.
            Err((StatusCode::BAD_REQUEST, _)) => {}
            Err(err) => return Err(err),
        }
    }
    while searches + cost(&query) <= SEARCHES {
        let ways = match counted_ways(app, &mut query, slot, &mut searches).await? {
            Some(ways) => ways,
            None if found.is_empty() => return Ok(None),
            None => break,
        };
        left_out.extend(ways.left_out);
        let Some(mut latest) = ways.itineraries.into_iter().next() else {
            break;
        };
        keep_latest(&mut found, latest.clone());
        let from = query.searched_time();
        if searches + cost(&query) <= SEARCHES
            && matches!(from, TimeBound::DepartAfter(_))
            && latest
                .legs
                .iter()
                .find(|leg| leg.is_ride())
                .is_some_and(PlannedLeg::is_transit)
            && !trains(&latest).is_empty()
        {
            let mut by_arrival = query.clone();
            by_arrival.time = TimeBound::ArriveBy(latest.arrival_min);
            by_arrival.day_offset = 0;
            let later = counted_ways(app, &mut by_arrival, slot, &mut searches)
                .await?
                .unwrap_or_default();
            left_out.extend(later.left_out);
            if let Some(later) = later.itineraries.into_iter().next()
                && later.departure_min > latest.departure_min
            {
                latest = later.clone();
                keep_latest(&mut found, later);
            }
        }
        query.day_offset = 0;
        match crate::routes::trips::step_clock(from, &latest) {
            Some(time) => query.time = time,
            None => break,
        }
    }
    Ok(Some(Ways {
        itineraries: found,
        left_out,
    }))
}

/// The trains of `itinerary`, without its Tube, DLR and tram rides.
fn trains(itinerary: &PlannedItinerary) -> Vec<&str> {
    itinerary
        .legs
        .iter()
        .filter(|leg| !leg.is_transit())
        .filter_map(|leg| match leg {
            PlannedLeg::Train { train_uid, .. } => Some(train_uid.as_str()),
            PlannedLeg::Transfer { .. } => None,
        })
        .collect()
}

/// Adds `next` to `found`. With the trains of one already there, the one
/// that leaves later stays.
fn keep_latest(found: &mut Vec<PlannedItinerary>, next: PlannedItinerary) {
    let same = found.iter_mut().find(|seen| {
        let uids = trains(seen);
        if uids.is_empty() {
            crate::routes::trips::same_journey(seen, &next)
        } else {
            uids == trains(&next)
        }
    });
    match same {
        Some(seen) if next.departure_min > seen.departure_min => *seen = next,
        Some(_) => {}
        None => found.push(next),
    }
}

/// `itineraries` (from [`departures`]) as options on `date`, with their
/// station and operator names (`regular_plan::options_from`: none
/// cancelled, none leaving before `now`).
pub(crate) async fn plan_options(
    app: &App,
    itineraries: &[PlannedItinerary],
    date: chrono::NaiveDate,
    now: DateTime<Utc>,
) -> Vec<PlanOption> {
    let mut codes: Vec<String> = Vec::new();
    let mut operators: Vec<String> = Vec::new();
    for itinerary in itineraries {
        codes.extend(journey_alternatives::station_codes(&itinerary.legs));
        for leg in &itinerary.legs {
            if let PlannedLeg::Train { operator, .. } = leg {
                operators.extend(operator.iter().cloned());
            }
        }
    }
    codes.sort();
    codes.dedup();
    operators.sort();
    operators.dedup();
    let names = journey_alternatives::station_names(&app.database, &codes).await;
    let operator_names = journey_alternatives::operator_names(&app.database, &operators).await;
    regular_plan::options_from(itineraries, date, now, &names, &operator_names)
}
