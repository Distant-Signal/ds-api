//! Mid-journey changes: alternatives, "I missed this train", replacing
//! part of a journey, and its revisions
//! (docs/superpowers/specs/2026-10-22-mid-journey-changes-design.md §7).
//!
//! Every route here is cookie-only (`AuthenticatedUser`) and owner-only:
//! a journey that is not the caller's answers 404, as every other journey
//! write does. None is a delegated route (D-8): a delegated client reads
//! the additive fields of `GET /Journeys/{id}` only.
//!
//! | Route | What |
//! |---|---|
//! | `GET .../legs/{legId}/alternatives?cause=` | Ranked alternatives from one leg |
//! | `POST .../legs/{legId}/replace` | Replace legs with given ones |
//! | `GET .../breaks/current?src=push` | The open break, its stored suggestions, `stale` |
//! | `POST .../breaks/{breakId}/dismiss` | Dismiss the open break |
//! | `POST .../replan/preview` | Re-plan the open break's suggestions now |
//! | `POST .../replan/accept` | Take a suggestion (`Idempotency-Key`) |
//! | `GET .../revisions` | Every plan, newest first |
//! | `POST .../revisions/{no}/revert` | Back to an earlier plan (the Undo) |
//! | `PUT .../suggestions-muted` | Mute suggestion pushes for this journey |
//!
//! `GET /Journeys/{id}` gains `openBreak`, `revisionCount`,
//! `suggestionsMuted` and per leg `replacesLegIds` through
//! [`detail_extras`]; there, for the owner, a break is opened (or marked
//! recovered) on read, so the in-app banner works without the sweep.

use std::collections::HashMap;

use axum::Json;
use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use chrono::{DateTime, Duration, NaiveDate, Utc};
use serde::{Deserialize, Serialize};

use crate::app::{App, Router};
use crate::auth::AuthenticatedUser;
use crate::data::alternative_ranking::{self, Context, TicketInfo, Weights};
use crate::data::booked_call::BookedCall;
use crate::data::journey_alternatives::{
    self, AlternativesLegFacts, Planned, SetInputs, Suggestion, SuggestionSet, TriggerTrain,
};
use crate::data::journey_breaks::{
    self, BreakRow, Cause, Detected, JudgedPlan, LegFacts, PlanChanged,
};
use crate::data::journey_feasibility::{self, JourneyTimings, LegTiming, TrainLegTiming};
use crate::data::journey_replace::{self, Freeze, Replaced, Replacement};
use crate::data::journey_revisions::{self, Reason, RevisionMeta};
use crate::data::journey_train_records;
use crate::data::{journeys, train_tracking};
use crate::routes::journey_itinerary::RouteError;
use crate::routes::journey_ref::{BreakId, JourneyId, LegId, LegParam, RevisionParam};
use crate::routes::trips::{ReplanQuery, ReplanSlot};

pub fn router() -> Router {
    Router::new()
        .route(
            "/Journeys/{journey_id}/legs/{leg_id}/alternatives",
            axum::routing::get(get_alternatives),
        )
        .route(
            "/Journeys/{journey_id}/legs/{leg_id}/replace",
            axum::routing::post(post_replace),
        )
        .route(
            "/Journeys/{journey_id}/breaks/current",
            axum::routing::get(get_current_break),
        )
        .route(
            "/Journeys/{journey_id}/breaks/{break_id}/dismiss",
            axum::routing::post(post_dismiss),
        )
        .route(
            "/Journeys/{journey_id}/replan/preview",
            axum::routing::post(post_preview),
        )
        .route(
            "/Journeys/{journey_id}/replan/accept",
            axum::routing::post(post_accept),
        )
        .route(
            "/Journeys/{journey_id}/revisions",
            axum::routing::get(get_revisions),
        )
        .route(
            "/Journeys/{journey_id}/revisions/{revision_no}/revert",
            axum::routing::post(post_revert),
        )
        .route(
            "/Journeys/{journey_id}/suggestions-muted",
            axum::routing::put(put_suggestions_muted),
        )
        .route(
            "/Journeys/{journey_id}/operator-filter",
            axum::routing::put(put_operator_filter),
        )
}

/// How long after a change the plan before it can be gone back to
/// whatever its trains are doing: the sheet's 30-second Undo, with room for
/// a slow network (§8.3, §14 Q12).
const UNDO_WINDOW: Duration = Duration::minutes(2);

/// The longest an "I missed this train" can be undone for: until the
/// replacement's first new train leaves, but never past this. The mistake
/// ("I didn't actually miss it") is noticed late, once the replacement is
/// on its way to being needed (DS-534).
const MISSED_UNDO_CAP: Duration = Duration::hours(1);

/// Now, as every route here judges it: `london_now`, which a test can pin.
pub(crate) fn now_utc() -> DateTime<Utc> {
    crate::routes::london_now().with_timezone(&Utc)
}

pub(crate) fn internal(operation: &'static str) -> impl Fn(anyhow::Error) -> RouteError {
    move |err| {
        if let Some((status, body)) = crate::unavailable::response_for(&err) {
            return RouteError::Legacy(status, body);
        }
        tracing::error!(error = ?err, operation, "journey replan request failed");
        RouteError::coded(
            StatusCode::INTERNAL_SERVER_ERROR,
            "internal_error",
            format!("failed to {operation}"),
        )
    }
}

fn not_found() -> RouteError {
    RouteError::coded(
        StatusCode::NOT_FOUND,
        "not_found",
        "no journey with that id",
    )
}

pub(crate) fn render(result: Result<Response, RouteError>) -> Response {
    result.unwrap_or_else(|err| err.render(false, "bad_request"))
}

/// The caller's journey, else 404.
pub(crate) async fn require_owner(
    app: &App,
    journey_id: i64,
    user_id: &str,
) -> Result<(), RouteError> {
    match journeys::journey_owner(&app.database, journey_id)
        .await
        .map_err(internal("read journey owner"))?
    {
        Some(owner) if owner == user_id => Ok(()),
        _ => Err(not_found()),
    }
}

// ---------------------------------------------------------------------------
// The journey as the break logic sees it
// ---------------------------------------------------------------------------

/// A journey's legs, their trains and their live timings, read once.
pub(crate) struct Analysis {
    pub legs: Vec<journeys::JourneyLegWithNamesRow>,
    pub states: Vec<Option<train_tracking::TrackedTrainState>>,
    pub timings: Option<JourneyTimings>,
    pub facts: Vec<LegFacts>,
    pub now: DateTime<Utc>,
    /// The plan judged, for what is written from this analysis.
    pub judged: JudgedPlan,
}

impl Analysis {
    fn timing(&self, index: usize) -> Option<&TrainLegTiming> {
        match self.timings.as_ref()?.timings.get(index)? {
            LegTiming::Train(timing) => Some(timing),
            LegTiming::Untracked { .. } | LegTiming::Unknown => None,
        }
    }

    fn is_train(&self, index: usize) -> bool {
        self.legs[index].kind == journeys::LEG_KIND_TRAIN
    }

    /// What leg `index`'s train had done at `self.now`: the facts a "did you
    /// really miss it?" check shows. A leg with no live timing has not left
    /// as far as DS knows.
    fn leg_facts(&self, index: usize) -> AlternativesLegFacts {
        AlternativesLegFacts {
            departed: self
                .timing(index)
                .is_some_and(|timing| timing.live_dep <= self.now),
            arrived: self.facts[index].arrived,
        }
    }

    fn board_crs(&self, index: usize) -> Option<String> {
        self.timing(index)
            .map(|t| t.board_crs.clone())
            .or_else(|| self.legs[index].origin_crs.clone())
            .or_else(|| {
                self.states[index]
                    .as_ref()
                    .and_then(|s| s.pin_origin_crs.clone())
            })
            .map(|crs| crs.trim().to_ascii_uppercase())
    }

    fn alight_crs(&self, index: usize) -> Option<String> {
        self.timing(index)
            .map(|t| t.alight_crs.clone())
            .or_else(|| self.legs[index].destination_crs.clone())
            .or_else(|| {
                self.states[index].as_ref().and_then(|s| {
                    s.pin_destination_crs
                        .clone()
                        .or_else(|| s.schedule_destination_crs.clone())
                })
            })
            .map(|crs| crs.trim().to_ascii_uppercase())
    }

    /// When the traveller can board leg `index`'s train, from the leg
    /// before it: when they are ready after it on live times, plus the
    /// change time. See [`live_ready_for`].
    pub(crate) fn ready_for(&self, index: usize) -> Option<DateTime<Utc>> {
        live_ready_for(self.timings.as_ref()?, index)
    }

    /// [`Self::ready_for`] without the owner's extra change minutes: when
    /// the traveller can get to the train at the earliest, which is what
    /// decides whether the original train can still be caught.
    pub(crate) fn ready_unbuffered_for(&self, index: usize) -> Option<DateTime<Utc>> {
        ready_for_with(self.timings.as_ref()?, index, false)
    }
}

/// When the traveller can board leg `index`'s train, from the leg before
/// it, on live times: that leg's live arrival (a train), or when the
/// traveller is ready after it (`ready_after`: an untracked leg shifted by
/// the delay of what came before it, or a timetabled leg re-timed), plus
/// the change time. The same time the connection rule judges the change
/// from, so an alternative is never offered that the rule calls missed.
///
/// An untracked previous leg falls back to its planned arrival only when
/// no live time can be worked out for it (an earlier leg has no times).
///
/// With the journey owner's extra change minutes (DS-757) in the change
/// time, and in the 5 minute fallback.
pub(crate) fn live_ready_for(timings: &JourneyTimings, index: usize) -> Option<DateTime<Utc>> {
    ready_for_with(timings, index, true)
}

/// [`live_ready_for`], `buffered` saying whether the owner's extra change
/// minutes count. Not buffered, it is the earliest the traveller can be at
/// the train at all.
pub(crate) fn ready_for_with(
    timings: &JourneyTimings,
    index: usize,
    buffered: bool,
) -> Option<DateTime<Utc>> {
    let previous = index.checked_sub(1)?;
    let next = match timings.timings.get(index) {
        Some(LegTiming::Train(timing)) => Some(timing),
        _ => None,
    };
    let (arrival, from_crs) = match timings.timings.get(previous)? {
        LegTiming::Train(t) => (t.live_arr, Some(t.alight_crs.as_str())),
        // A timetabled leg (DS-237): its re-timed arrival, which has no
        // planned one to fall back to.
        LegTiming::Untracked { rides, .. } if !rides.is_empty() => {
            ((*timings.ready_after.get(previous)?)?, None)
        }
        // A walk or a Tube ride starts when the traveller gets there, so
        // it ends late when they do (DS-638); the planned arrival only
        // when nothing before it has times.
        LegTiming::Untracked {
            arrival: Some(arrival),
            ..
        } => (
            timings
                .ready_after
                .get(previous)
                .copied()
                .flatten()
                .unwrap_or(*arrival),
            None,
        ),
        LegTiming::Untracked { .. } | LegTiming::Unknown => return None,
    };
    let walk = timings
        .timings
        .get(previous)
        .map_or(0, journey_feasibility::walk_minutes);
    let change = if buffered {
        next.and_then(|next| timings.change_minutes(from_crs, arrival, next, walk))
            .unwrap_or(5 + timings.rules.extra_change_minutes)
    } else {
        next.and_then(|next| timings.change_minutes_unbuffered(from_crs, arrival, next, walk))
            .unwrap_or(5)
    };
    Some(arrival + Duration::minutes(i64::from(change)))
}

/// Whether the traveller can still catch leg `index`'s own train: it is
/// served, not cancelled, has not left, and leaves at or after `ready`
/// (when they are ready to board it, live arrival plus the change time:
/// the connection rule's own bound), in whole minutes floored
/// ([`journey_feasibility::floor_minute`]) as that rule compares them.
pub(crate) fn original_catchable(
    timing: Option<&TrainLegTiming>,
    cancelled: bool,
    ready: Option<DateTime<Utc>>,
    now: DateTime<Utc>,
) -> bool {
    timing.is_some_and(|t| {
        t.served
            && !cancelled
            && t.live_dep > now
            && ready.is_none_or(|ready| {
                journey_feasibility::floor_minute(t.live_dep)
                    >= journey_feasibility::floor_minute(ready)
            })
    })
}

/// Reads a journey for the break logic: legs, train states with their
/// stops, live timings, and which legs are travelled.
pub(crate) async fn analyse(
    app: &App,
    journey_id: i64,
    now: DateTime<Utc>,
) -> anyhow::Result<Analysis> {
    let legs = journeys::list_legs_for_journey(&app.database, journey_id).await?;
    let ids: Vec<i64> = legs
        .iter()
        .filter_map(|leg| leg.train_subscription_id)
        .collect();
    let by_id = train_tracking::get_by_tracking_ids(&app.database, &ids).await?;
    // The departure boards, read as the journey page reads them: the ETA
    // overlay below and the skipped-stop check (review J2: without it a
    // page read opened a `skipped_stop` break and the next sweep ended it
    // as recovered, over and over).
    let raw_states: Vec<Option<&train_tracking::TrackedTrainState>> = legs
        .iter()
        .map(|leg| by_id.get(&leg.train_subscription_id?))
        .collect();
    let boards = LegBoards::read(app, journey_id, &legs, &raw_states).await;
    let (indexes, states): (Vec<usize>, Vec<train_tracking::TrackedTrainState>) = raw_states
        .iter()
        .enumerate()
        .filter_map(|(index, state)| {
            let state = (*state)?.clone();
            let origin_board = crate::routes::train::darwin_blend_origin_crs(&state)
                .and_then(|crs| boards.board(crs));
            Some((
                index,
                crate::routes::train::apply_darwin_eta(state, origin_board),
            ))
        })
        .unzip();
    let built = crate::routes::train::attach_journey_stops_batch(app, states).await;
    let mut leg_states: Vec<Option<train_tracking::TrackedTrainState>> =
        legs.iter().map(|_| None).collect();
    for (index, state) in indexes.into_iter().zip(built) {
        leg_states[index] = Some(state);
    }
    // Timetabled legs as the journey page reads them (DS-237), so the sweep
    // and the page judge the same re-timed changes.
    let keys: Vec<_> = legs
        .iter()
        .map(journeys::JourneyLegWithNamesRow::timetable_key)
        .collect();
    let timetables = crate::data::timetabled_legs::resolve_all(&app.database, &keys).await;
    // The page's own judgement of each leg's arrival (`data::leg_arrival`):
    // a train cancelled after the passenger got off is not a cancelled
    // leg, here as on the page, or the sweep and the page would open and
    // end the same break in turn. Best effort, as on the page.
    let leg_arrivals = crate::data::leg_arrival::for_legs(&app.database, &legs, &by_id)
        .await
        .unwrap_or_else(|err| {
            tracing::warn!(error = ?err, journey_id, "could not read leg arrivals; judging cancellations on the whole train");
            vec![crate::data::leg_arrival::LegArrival::default(); legs.len()]
        });
    let inputs =
        crate::routes::journeys::leg_inputs(&legs, &leg_states, &timetables, &leg_arrivals);
    // The journey owner's own extra change minutes (DS-757), for the sweep
    // and every caller of this alike. A failed read judges without it.
    let extra = crate::data::preferences::journey_owner_change_extra_minutes(
        &app.database,
        journey_id,
    )
    .await
    .unwrap_or_else(|err| {
        tracing::warn!(error = ?err, journey_id, "could not read the owner's change time setting");
        0
    });
    let mut timings =
        journey_feasibility::journey_timings(&app.database, &inputs, now, extra).await;
    let leg_ids: Vec<i64> = legs.iter().map(|leg| leg.id).collect();
    // A change a `connection_missed` break holds stays missed near the
    // minimum (DS-638 hysteresis), for the sweep and every caller alike.
    if let Some(timings) = timings.as_mut() {
        journey_breaks::apply_hysteresis(&app.database, journey_id, &leg_ids, timings).await;
    }
    let mut conn = app.database.acquire().await?;
    let arrivals = journey_breaks::leg_arrivals(&mut conn, &leg_ids, now).await?;
    drop(conn);
    let facts = legs
        .iter()
        .zip(&leg_states)
        .zip(&leg_arrivals)
        .map(|((leg, state), arrival)| LegFacts {
            leg_id: leg.id,
            is_train: leg.kind == journeys::LEG_KIND_TRAIN && leg.train_subscription_id.is_some(),
            trains_id: state.as_ref().and_then(|s| s.trains_id),
            whole_cancelled: !arrival.arrived
                && state
                    .as_ref()
                    .is_some_and(|s| s.status.as_deref() == Some("cancelled")),
            skipped: boards.skipped(leg, state.as_ref()),
            travelled: arrivals
                .iter()
                .any(|arrival| arrival.id == leg.id && arrival.travelled(now)),
            arrived: arrivals
                .iter()
                .any(|arrival| arrival.id == leg.id && arrival.train_ran()),
        })
        .collect();
    Ok(Analysis {
        judged: JudgedPlan::new(&legs, extra),
        legs,
        states: leg_states,
        timings,
        facts,
        now,
    })
}

/// The departure boards [`analyse`] reads, and each leg train's true
/// origin: the same reads `GET /Journeys/{id}` makes for its ETA overlay
/// and `legSkip`, so the sweep and a page read judge a journey alike.
/// Best effort, as on the page: a failed read means no overlay and no
/// skip.
struct LegBoards {
    samples: HashMap<String, common::StationSample>,
    train_origins: HashMap<i64, String>,
}

impl LegBoards {
    async fn read(
        app: &App,
        journey_id: i64,
        legs: &[journeys::JourneyLegWithNamesRow],
        states: &[Option<&train_tracking::TrackedTrainState>],
    ) -> Self {
        let trains_ids: Vec<i64> = states
            .iter()
            .filter_map(|state| state.and_then(|s| s.trains_id))
            .collect();
        let train_origins: HashMap<i64, String> = if trains_ids.is_empty() {
            HashMap::new()
        } else {
            sqlx::query_as::<_, (i64, String)>(
                "SELECT id, origin_crs FROM trains WHERE id = ANY($1) AND origin_crs IS NOT NULL",
            )
            .bind(&trains_ids)
            .fetch_all(&app.database)
            .await
            .map_or_else(
                |err| {
                    tracing::warn!(error = ?err, journey_id, "could not read leg train origins");
                    HashMap::new()
                },
                |rows| rows.into_iter().collect(),
            )
        };
        let mut board_crs: Vec<String> = Vec::new();
        for (leg, state) in legs.iter().zip(states) {
            let Some(state) = state else {
                continue;
            };
            board_crs
                .extend(crate::routes::train::darwin_blend_origin_crs(state).map(str::to_string));
            if leg.origin_crs.is_some() && leg.destination_crs.is_some() {
                board_crs.extend(leg.origin_crs.clone());
                board_crs.extend(
                    state
                        .trains_id
                        .and_then(|id| train_origins.get(&id))
                        .cloned(),
                );
            }
        }
        board_crs.sort();
        board_crs.dedup();
        let samples = if board_crs.is_empty() {
            HashMap::new()
        } else {
            crate::data::queries::latest_station_samples_for_crs_batch(&app.database, &board_crs)
                .await
                .unwrap_or_else(|err| {
                    tracing::warn!(error = ?err, journey_id, "could not read departure boards for the journey's legs");
                    HashMap::new()
                })
        };
        Self {
            samples,
            train_origins,
        }
    }

    fn board(&self, crs: &str) -> Option<&common::StationSample> {
        self.samples.get(&crate::data::queries::normalize_code(crs))
    }

    /// Whether `leg`'s train skips its boarding or alighting stop, as the
    /// page's `legSkip` says.
    fn skipped(
        &self,
        leg: &journeys::JourneyLegWithNamesRow,
        state: Option<&train_tracking::TrackedTrainState>,
    ) -> bool {
        let (Some(origin_crs), Some(destination_crs), Some(state)) = (
            leg.origin_crs.as_deref(),
            leg.destination_crs.as_deref(),
            state,
        ) else {
            return false;
        };
        let Some(trains_id) = state.trains_id else {
            return false;
        };
        let match_target = state
            .pin_destination_crs
            .as_deref()
            .or(state.next_calling_point.as_deref());
        let status = crate::data::station_skip::leg_skip_status_from_samples(
            &self.samples,
            self.train_origins.get(&trains_id).map(String::as_str),
            origin_crs,
            destination_crs,
            match_target,
        );
        status.origin_skipped || status.destination_skipped
    }
}

// ---------------------------------------------------------------------------
// Planning the alternatives
// ---------------------------------------------------------------------------

/// Why alternatives are wanted from a leg (`?cause=`), and the `cause` of
/// `POST .../legs/{legId}/replace`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize, ts_rs::TS)]
#[ts(rename = "AlternativesCause")]
#[serde(rename_all = "camelCase")]
pub(crate) enum AskCause {
    Missed,
    Cancelled,
    Connection,
    Choice,
}

/// A journey alternatives' search (`ReplanQuery::depart_after`) that also
/// looks at the next service date once past `date`'s midnight, so a traveller
/// who misses the last train of the night is offered the first one of the
/// morning. The caller adds `next_morning_if` for a traveller who gave up on
/// a train: from 20:00 on `date`, or when `date` has nothing, the next date
/// is searched too. Only these searches ask: the regular journeys plan sweep
/// builds its queries itself and never crosses midnight.
fn across_midnight_query(
    origin: String,
    destination: String,
    date: NaiveDate,
    depart_after_min: u32,
    results: &'static str,
    max_changes: u32,
    operator_rule: Option<trip_planner::OperatorRule>,
) -> ReplanQuery {
    ReplanQuery::depart_after(
        origin,
        destination,
        date,
        depart_after_min,
        results,
        max_changes,
        operator_rule,
    )
    .across_midnight()
}

/// How many next departures are searched one by one besides the options
/// set (a Pareto set keeps only the earliest arrival per number of changes,
/// so the next few trains, what a traveller who just missed one wants to
/// see, need their own searches).
const NEXT_DEPARTURES: usize = 3;

/// The next `count` ways there from `query`'s time: `fastest` searches,
/// each from a minute after the previous one's departure, leaving out an
/// itinerary whose first train is `skip_uid` (the train being replaced).
async fn next_departures(
    app: &App,
    mut query: ReplanQuery,
    count: usize,
    skip_uid: Option<&str>,
    slot: ReplanSlot,
) -> Result<Vec<crate::data::trip_planning_itinerary::PlannedItinerary>, RouteError> {
    let mut found = Vec::new();
    for _ in 0..=count {
        let Some(list) = crate::routes::trips::plan_for_journey(app, &query, slot)
            .await
            .map_err(RouteError::from)?
        else {
            break;
        };
        let Some(first) = list.into_iter().next() else {
            break;
        };
        let next_min = first.departure_min + 1;
        let first_uid = first.legs.iter().find_map(|leg| match leg {
            crate::data::trip_planning_itinerary::PlannedLeg::Train { train_uid, .. } => {
                Some(train_uid.as_str())
            }
            crate::data::trip_planning_itinerary::PlannedLeg::Transfer { .. } => None,
        });
        let has_train = first_uid.is_some();
        if !has_train || first_uid != skip_uid {
            found.push(first);
        }
        // With no train (only a walk) every next search finds it again.
        if found.len() >= count
            || !has_train
            || query.depart_after_min().is_none_or(|from| next_min <= from)
        {
            break;
        }
        query.time = crate::data::trip_planning_itinerary::TimeBound::DepartAfter(next_min);
    }
    Ok(found)
}

/// The change cap a replan searches with: the number of train legs being
/// replaced (the replacement must be able to carry that many trains), never
/// below the configured default for an omitted `maxChanges`
/// (`TRIP_PLAN_DEFAULT_MAX_CHANGES`, 8 by code default), so a long
/// cross-country journey is replanned with the headroom a fresh plan gets.
fn replan_max_changes(train_legs_replaced: usize, default_max_changes: u32) -> u32 {
    u32::try_from(train_legs_replaced)
        .unwrap_or(0)
        .max(default_max_changes)
}

/// Plans and ranks the alternatives from leg `index` of `analysis` (§5.6):
/// the journey's final rail destination by the options search, the next
/// booked train leg by a rejoin search, and the replaced trains' operators
/// by a same-operator search (R1). `cause`/`fault` are the break's
/// (`user_choice`/`none` for a free choice).
#[expect(
    clippy::too_many_lines,
    clippy::too_many_arguments,
    reason = "long but linear: inputs, three searches, ranking inputs, the set; each argument is \
              an independent input"
)]
pub(crate) async fn plan_suggestions(
    app: &App,
    journey_id: i64,
    analysis: &Analysis,
    index: usize,
    cause: &str,
    fault: &str,
    fingerprint: &str,
    slot: ReplanSlot,
    origin_override: Option<String>,
) -> Result<SuggestionSet, RouteError> {
    let started = std::time::Instant::now();
    let trigger_label = match slot {
        ReplanSlot::Request => "request",
        ReplanSlot::Sweep => "sweep",
        ReplanSlot::Regular => "regular",
    };
    let now = analysis.now;
    let legs = &analysis.legs;
    let Some(last_train) = (0..legs.len()).rev().find(|&i| analysis.is_train(i)) else {
        return Err(RouteError::coded(
            StatusCode::UNPROCESSABLE_ENTITY,
            "no_train_leg",
            "This journey has no train to find another for.",
        ));
    };
    if index > last_train || !analysis.is_train(index) {
        return Err(RouteError::coded(
            StatusCode::UNPROCESSABLE_ENTITY,
            "not_a_train_leg",
            "Other trains can be found for a train leg only.",
        ));
    }
    // The traveller's own starting point, when they are not at the leg's
    // boarding station (DS-534); it only moves where the searches start.
    let (Some(origin), Some(destination)) = (
        origin_override.or_else(|| analysis.board_crs(index)),
        analysis.alight_crs(last_train),
    ) else {
        return Err(RouteError::coded(
            StatusCode::UNPROCESSABLE_ENTITY,
            "no_stations",
            "This leg has no stations to search from yet.",
        ));
    };
    let timing = analysis.timing(index);
    let ready = analysis.ready_for(index);
    // The leg's own train, when the traveller can still catch it on live
    // times (DS-638): it stays an option, as the current plan. Judged on
    // the time without the owner's extra change minutes (DS-757): a train
    // that is tight for them but still makeable stays offered, while the
    // other trains are offered from the buffered `ready`.
    let keep_original = ready.is_some()
        && matches!(cause, "connection" | "user_choice")
        && original_catchable(
            timing,
            analysis.facts[index].whole_cancelled,
            analysis.ready_unbuffered_for(index),
            now,
        );
    let depart_after = match cause {
        "user_choice" => ready
            .or_else(|| timing.map(|t| t.sched_dep - Duration::minutes(60)))
            .unwrap_or(now)
            .max(now),
        _ => ready.unwrap_or(now).max(now),
    };
    let date = timing.map_or(legs[index].service_date, |t| t.date);
    let depart_after_min =
        crate::data::trip_plan_live::service_minute(date, depart_after).unwrap_or(0);
    let train_legs_replaced = (index..=last_train)
        .filter(|&i| analysis.is_train(i))
        .count();
    let max_changes = replan_max_changes(
        train_legs_replaced,
        crate::data::trip_planning_itinerary::default_max_changes_setting(),
    );
    let last_leg_id = legs[last_train].id;
    // A traveller who gave up on a train (missed, cancelled, a connection
    // lost) is offered the next morning's first trains straight away; one
    // choosing another train, which has not gone, is not (DS-534).
    let next_morning = cause != "user_choice";

    // The replaced trains' operators, and the tickets on them.
    let replaced_uids: Vec<String> = (index..=last_train)
        .filter_map(|i| analysis.timing(i).map(|t| t.uid.clone()))
        .collect();
    let operators =
        crate::data::train_operator::operators_for_trains(&app.database, &replaced_uids, date)
            .await
            .unwrap_or_default();
    let mut replaced_operators: Vec<String> = replaced_uids
        .iter()
        .filter_map(|uid| operators.get(uid).map(|op| op.code.clone()))
        .collect();
    replaced_operators.dedup();
    // The operator filter the journey was planned with (spec 2026-10-31
    // §5.6): every search below honours it.
    let operator_filter = crate::data::journey_operator_filter::load(&app.database, journey_id)
        .await
        .map_err(|err| internal("read the operator filter")(err))?;
    let filter_rule = operator_filter
        .as_ref()
        .and_then(crate::data::journey_operator_filter::JourneyOperatorFilter::rule);
    let subscription_ids: Vec<i64> = (index..=last_train)
        .filter_map(|i| legs[i].train_subscription_id)
        .collect();
    let tickets: Vec<(Option<String>, Option<String>)> = sqlx::query_as(
        "SELECT ticket_type, operator FROM tracked_train_tickets WHERE tracked_train_id = ANY($1)",
    )
    .bind(&subscription_ids)
    .fetch_all(&app.database)
    .await
    .map_err(|err| internal("read tickets")(err.into()))?;
    let tickets: Vec<TicketInfo> = tickets
        .into_iter()
        .map(|(ticket_type, operator)| TicketInfo {
            ticket_type,
            // A leg's ticket details keep the one company's ATOC code
            // there (`leg_tickets`); older free text names one.
            operator_atoc: operator.as_deref().and_then(|text| {
                crate::data::delay_repay_rules::atoc_for_operator_text(text)
                    .map(str::to_string)
                    .or_else(|| {
                        let code = text.trim();
                        (code.len() == 2 && code.chars().all(|c| c.is_ascii_alphanumeric()))
                            .then(|| code.to_ascii_uppercase())
                    })
            }),
            operator_only: operator
                .as_deref()
                .is_some_and(|text| !text.trim().is_empty()),
        })
        .collect();

    // The three searches.
    let mut plans: Vec<Planned> = Vec::new();
    let main = crate::routes::trips::plan_for_journey(
        app,
        &across_midnight_query(
            origin.clone(),
            destination.clone(),
            date,
            depart_after_min,
            "options",
            max_changes,
            filter_rule.clone(),
        )
        .next_morning_if(next_morning),
        slot,
    )
    .await
    .map_err(RouteError::from)?;
    plans.extend(main.into_iter().flatten().map(|itinerary| Planned {
        itinerary,
        date,
        through_leg_id: last_leg_id,
        rejoins_leg_id: None,
        operator_only: None,
        outside_operator_filter: false,
    }));
    let excluded_uid = timing.filter(|_| !keep_original).map(|t| t.uid.clone());
    if keep_original && let Some(original) = timing {
        // The earliest way there from the leg's own departure: the
        // original train, when it still gets there first.
        let from = crate::data::trip_plan_live::service_minute(date, original.live_dep)
            .unwrap_or(depart_after_min);
        let kept = next_departures(
            app,
            across_midnight_query(
                origin.clone(),
                destination.clone(),
                date,
                from,
                "fastest",
                max_changes,
                filter_rule.clone(),
            ),
            1,
            None,
            slot,
        )
        .await?;
        plans.extend(kept.into_iter().map(|itinerary| Planned {
            itinerary,
            date,
            through_leg_id: last_leg_id,
            rejoins_leg_id: None,
            operator_only: None,
            outside_operator_filter: false,
        }));
    }
    let next = next_departures(
        app,
        across_midnight_query(
            origin.clone(),
            destination.clone(),
            date,
            depart_after_min,
            "fastest",
            max_changes,
            filter_rule.clone(),
        )
        .next_morning_if(next_morning),
        NEXT_DEPARTURES,
        excluded_uid.as_deref(),
        slot,
    )
    .await?;
    plans.extend(next.into_iter().map(|itinerary| Planned {
        itinerary,
        date,
        through_leg_id: last_leg_id,
        rejoins_leg_id: None,
        operator_only: None,
        outside_operator_filter: false,
    }));
    if let Some(next) = (index + 1..=last_train).find(|&i| analysis.is_train(i))
        && let (Some(next_timing), Some(next_board)) =
            (analysis.timing(next), analysis.board_crs(next))
        && next_board != origin
    {
        let change = analysis
            .timings
            .as_ref()
            .and_then(|t| t.change_minutes(None, next_timing.live_dep, next_timing, 0))
            .unwrap_or(5);
        let deadline = next_timing.live_dep - Duration::minutes(i64::from(change));
        let rejoin = crate::routes::trips::plan_for_journey(
            app,
            &across_midnight_query(
                origin.clone(),
                next_board,
                date,
                depart_after_min,
                "fastest",
                max_changes,
                filter_rule.clone(),
            )
            .next_morning_if(next_morning),
            slot,
        )
        .await
        .map_err(RouteError::from)?;
        plans.extend(
            rejoin
                .into_iter()
                .flatten()
                .filter(|itinerary| {
                    crate::data::trip_plan_live::service_instant(date, itinerary.arrival_min)
                        .is_some_and(|arrival| arrival <= deadline)
                })
                .map(|itinerary| Planned {
                    itinerary,
                    date,
                    through_leg_id: legs[next - 1].id,
                    rejoins_leg_id: Some(legs[next].id),
                    operator_only: None,
                    outside_operator_filter: false,
                }),
        );
    }
    // The ticket's "same operator" search: those operators' CIF trains,
    // buses and ferries (one code covers all three, from the graph's
    // `schedule_services` operators), with the Tube and any transit free to
    // use between them (operator filtering spec §5.6, §6.3).
    let ticket_operators = operator_filter.as_ref().map_or_else(
        || replaced_operators.clone(),
        |filter| filter.narrow_ticket_operators(&replaced_operators),
    );
    let same_operators = schedule_query::OperatorMask::of(
        ticket_operators
            .iter()
            .filter_map(|code| schedule_query::OperatorId::from_atoc(code)),
    );
    if !same_operators.is_empty() {
        let same = next_departures(
            app,
            across_midnight_query(
                origin.clone(),
                destination.clone(),
                date,
                depart_after_min,
                "fastest",
                max_changes,
                Some(trip_planner::OperatorRule::only(same_operators).cif_trains_only()),
            )
            .next_morning_if(next_morning),
            2,
            excluded_uid.as_deref(),
            slot,
        )
        .await?;
        plans.extend(same.into_iter().map(|itinerary| Planned {
            itinerary,
            date,
            through_leg_id: last_leg_id,
            rejoins_leg_id: None,
            operator_only: None,
            outside_operator_filter: false,
        }));
    }

    // A "prefer" filter (spec §5.6): its own search, on only those
    // operators, labelled; kept within twice the alternatives' detour
    // allowance of the best other route, as on `/Trips/plan`.
    if let Some(filter) = operator_filter.as_ref().filter(|f| f.mode == "prefer") {
        let preferred = next_departures(
            app,
            across_midnight_query(
                origin.clone(),
                destination.clone(),
                date,
                depart_after_min,
                "fastest",
                max_changes,
                Some(trip_planner::OperatorRule::only(filter.mask())),
            )
            .next_morning_if(next_morning),
            1,
            excluded_uid.as_deref(),
            slot,
        )
        .await?;
        let best = plans
            .iter()
            .min_by_key(|p| p.itinerary.arrival_min)
            .map(|p| (p.itinerary.departure_min, p.itinerary.arrival_min));
        plans.extend(
            preferred
                .into_iter()
                .filter(|itinerary| {
                    best.is_none_or(|(departure, arrival)| {
                        let allowance = 2 * trip_planner::options::allowance_minutes(
                            arrival.saturating_sub(departure),
                        );
                        itinerary.arrival_min <= arrival + allowance
                    })
                })
                .map(|itinerary| Planned {
                    itinerary,
                    date,
                    through_leg_id: last_leg_id,
                    rejoins_leg_id: None,
                    operator_only: Some(filter.codes.clone()),
                    outside_operator_filter: false,
                }),
        );
    }
    // The filter left nothing: the best route without it, flagged, so a
    // stored preference never strands a traveller (spec §5.6, approved
    // 2026-10-31).
    if filter_rule.is_some() && plans.is_empty() {
        let fallback = next_departures(
            app,
            across_midnight_query(
                origin.clone(),
                destination.clone(),
                date,
                depart_after_min,
                "fastest",
                max_changes,
                None,
            )
            .next_morning_if(next_morning),
            1,
            excluded_uid.as_deref(),
            slot,
        )
        .await?;
        plans.extend(fallback.into_iter().map(|itinerary| Planned {
            itinerary,
            date,
            through_leg_id: last_leg_id,
            rejoins_leg_id: None,
            operator_only: None,
            outside_operator_filter: true,
        }));
    }

    // Booked arrival at the destination, from the compensation baseline.
    let booked_arrival: Option<DateTime<Utc>> = sqlx::query_scalar(
        "SELECT l.booked_arrival FROM journey_revisions r \
         JOIN journey_revision_legs l ON l.revision_id = r.id \
         WHERE r.journey_id = $1 AND r.is_compensation_baseline AND l.kind = 'train' \
         ORDER BY l.position DESC LIMIT 1",
    )
    .bind(journey_id)
    .fetch_optional(&app.database)
    .await
    .map_err(|err| internal("read booked arrival")(err.into()))?
    .flatten();
    let booked_departure = timing.map(|t| t.sched_dep);

    let board = analysis.board_crs(index);
    let mut codes: Vec<String> = vec![origin.clone(), destination.clone()];
    codes.extend(board.clone());
    for planned in &plans {
        codes.extend(journey_alternatives::station_codes(&planned.itinerary.legs));
    }
    let state = analysis.states[index].as_ref();
    codes.extend(analysis.alight_crs(index));
    codes.extend(state.and_then(|s| s.schedule_destination_crs.clone()));
    codes.sort();
    codes.dedup();
    let names = journey_alternatives::station_names(&app.database, &codes).await;
    let mut operator_codes: Vec<String> = plans
        .iter()
        .flat_map(|p| &p.itinerary.legs)
        .filter_map(|leg| match leg {
            crate::data::trip_planning_itinerary::PlannedLeg::Train { operator, .. } => {
                operator.clone()
            }
            crate::data::trip_planning_itinerary::PlannedLeg::Transfer { .. } => None,
        })
        .collect();
    operator_codes.sort();
    operator_codes.dedup();
    let operator_names = journey_alternatives::operator_names(&app.database, &operator_codes).await;
    let name_of = |crs: Option<String>| crs.and_then(|c| names.get(c.trim()).cloned());
    let trigger = Some(TriggerTrain {
        leg_id: legs[index].id,
        leg_public_id: String::new(),
        departure: booked_departure,
        origin_name: board.as_ref().and_then(|crs| names.get(crs).cloned()),
        destination_name: name_of(analysis.alight_crs(index)),
        train_destination_name: name_of(state.and_then(|s| s.schedule_destination_crs.clone())),
    });
    let constraint = alternative_ranking::ticket_constraint(&tickets, &replaced_operators);
    let set = journey_alternatives::build_set(
        plans,
        &SetInputs {
            fingerprint: fingerprint.to_string(),
            from_leg_id: legs[index].id,
            origin_crs: origin,
            destination_crs: destination,
            depart_after,
            booked_arrival,
            trigger,
            exclude_train: timing
                .filter(|_| !keep_original)
                .map(|t| (t.uid.clone(), t.date)),
            earliest_departure: ready,
            context: Context {
                constraint,
                entitlement: alternative_ranking::entitlement(cause, fault, booked_departure),
                replaced_operators,
                weights: Weights::default(),
            },
            now,
        },
        &names,
        &operator_names,
    );
    metrics::histogram!(
        ds_runtime::metrics::metric_name("api_journey_break_suggestions_seconds"),
        "trigger" => trigger_label
    )
    .record(started.elapsed().as_secs_f64());
    metrics::counter!(
        ds_runtime::metrics::metric_name("api_journey_break_suggestions_total"),
        "result" => if set.suggestions.is_empty() { "none" } else { "found" }
    )
    .increment(1);
    Ok(set)
}

// ---------------------------------------------------------------------------
// GET /Journeys/{id}'s additions
// ---------------------------------------------------------------------------

/// The open break as `GET /Journeys/{id}` serves it.
#[derive(Debug, Clone, Serialize, ts_rs::TS, schemars::JsonSchema)]
#[serde(rename_all = "camelCase")]
pub(crate) struct OpenBreakSummary {
    // Deprecated (DS-534): use `public_id`. `0` for a reader who is not the
    // journey's owner (a group member or follower), which has no use for it.
    pub id: i64,
    // The break's opaque id.
    pub public_id: String,
    #[ts(as = "crate::ts_values::BreakCause")]
    #[schemars(with = "crate::ts_values::BreakCause")]
    pub cause: String,
    #[ts(as = "crate::ts_values::BreakFault")]
    #[schemars(with = "crate::ts_values::BreakFault")]
    pub fault: String,
    pub severity: i16,
    // Deprecated (DS-534): use `trigger_leg_public_id`.
    pub trigger_leg_id: Option<i64>,
    // The trigger leg's opaque id; `null` with it.
    pub trigger_leg_public_id: Option<String>,
    pub detected_at: DateTime<Utc>,
    pub suggestions_ready: bool,
    pub stale: bool,
    /// The sheet's headline facts, when suggestions are stored: where, to
    /// where, and the best option's arrival.
    pub station_name: Option<String>,
    pub destination_name: Option<String>,
    pub suggestion_count: usize,
    pub first_arrival: Option<DateTime<Utc>>,
}

impl OpenBreakSummary {
    /// `is_owner`: whether the reader owns the journey. Only the owner is
    /// given the numeric `id`; every other reader gets `0` and the
    /// `public_id` (stage 2a of DS-534's opaque ids).
    fn from_row(row: &BreakRow, now: DateTime<Utc>, is_owner: bool) -> Self {
        let set: Option<SuggestionSet> = row
            .suggestions
            .clone()
            .and_then(|value| serde_json::from_value(value).ok());
        Self {
            id: if is_owner { row.id } else { 0 },
            public_id: row.public_id.clone(),
            cause: row.cause.clone(),
            fault: row.fault.clone(),
            severity: row.severity,
            trigger_leg_id: row.trigger_leg_id,
            trigger_leg_public_id: row.trigger_leg_public_id.clone(),
            detected_at: row.detected_at,
            suggestions_ready: set.is_some(),
            stale: set
                .as_ref()
                .is_none_or(|set| set.is_stale(&row.fingerprint, now)),
            station_name: set.as_ref().and_then(|s| s.origin_name.clone()),
            destination_name: set.as_ref().and_then(|s| s.destination_name.clone()),
            suggestion_count: set.as_ref().map_or(0, |s| s.suggestions.len()),
            first_arrival: set
                .as_ref()
                .and_then(|s| s.suggestions.first().map(|f| f.arrival)),
        }
    }
}

/// What `GET /Journeys/{id}` gains (flattened into its response).
#[derive(Debug, Clone, Default, Serialize, ts_rs::TS, schemars::JsonSchema)]
#[serde(rename_all = "camelCase")]
pub(crate) struct DetailExtras {
    /// The open break, `null` when the journey works.
    pub open_break: Option<OpenBreakSummary>,
    /// How many plans the journey has had (1: only the booked one).
    pub revision_count: i64,
    /// Suggestion pushes muted for this journey (owner only).
    #[serde(skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub suggestions_muted: Option<bool>,
    /// The `/plan` operator filter the journey keeps (owner only; additive,
    /// 2026-10-31). Absent when it has none.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub operator_filter: Option<crate::data::journey_operator_filter::JourneyOperatorFilter>,
    /// Per current leg, the legs of the plan before it that it replaced.
    #[serde(skip)]
    #[ts(skip)]
    pub replaces: HashMap<i64, Vec<i64>>,
}

/// One leg as [`detail_extras`] judges it.
pub(crate) struct DetailLeg {
    pub id: i64,
    pub is_train: bool,
    pub trains_id: Option<i64>,
    pub cancelled: bool,
    pub skipped: bool,
}

/// What a journey page read before it judged the plan.
pub(crate) struct PageRead {
    /// The open break, read before anything live: one opened since is about
    /// something this read may not have seen, so it isn't this read's to end.
    pub open: anyhow::Result<Option<BreakRow>>,
    pub judged: JudgedPlan,
}

/// [`DetailExtras`] for a journey page read. For the owner
/// (`owner_user_id`), the page's own judgement opens a break (or ends one
/// the plan has recovered from) so the in-app banner never waits for the
/// sweep; nobody else's read writes anything. Best effort: a failure logs and
/// leaves the fields empty.
pub(crate) async fn detail_extras(
    app: &App,
    journey_id: i64,
    owner_user_id: Option<&str>,
    read: PageRead,
    legs: &[DetailLeg],
    timings: Option<&JourneyTimings>,
    now: DateTime<Utc>,
) -> DetailExtras {
    match detail_extras_inner(app, journey_id, owner_user_id, read, legs, timings, now).await {
        Ok(extras) => extras,
        Err(err) => {
            tracing::warn!(error = ?err, journey_id, "could not read the journey's breaks or revisions");
            DetailExtras::default()
        }
    }
}

async fn detail_extras_inner(
    app: &App,
    journey_id: i64,
    owner_user_id: Option<&str>,
    read: PageRead,
    legs: &[DetailLeg],
    timings: Option<&JourneyTimings>,
    now: DateTime<Utc>,
) -> anyhow::Result<DetailExtras> {
    let pool = &app.database;
    let PageRead { open, judged } = read;
    let mut open = open?;
    if let Some(user_id) = owner_user_id
        && let Some(timings) = timings
        && open.as_ref().is_none_or(|b| b.cause != "user_missed")
    {
        let ids: Vec<i64> = legs.iter().map(|l| l.id).collect();
        let mut conn = pool.acquire().await?;
        let arrivals = journey_breaks::leg_arrivals(&mut conn, &ids, now).await?;
        drop(conn);
        let facts: Vec<LegFacts> = legs
            .iter()
            .map(|leg| LegFacts {
                leg_id: leg.id,
                is_train: leg.is_train,
                trains_id: leg.trains_id,
                whole_cancelled: leg.cancelled,
                skipped: leg.skipped,
                travelled: arrivals
                    .iter()
                    .any(|arrival| arrival.id == leg.id && arrival.travelled(now)),
                arrived: arrivals
                    .iter()
                    .any(|arrival| arrival.id == leg.id && arrival.train_ran()),
            })
            .collect();
        let written = if let Some(found) =
            journey_breaks::detect(&facts, &timings.timings, &timings.connections)
        {
            let detected = Detected {
                cause: found.cause,
                fault: "operator",
                severity: found.cause.base_severity(),
                trigger_leg_id: Some(found.trigger_leg_id),
                trigger_trains_id: found.trigger_trains_id,
                break_position: i32::try_from(found.index + 1)?,
                fingerprint: journey_breaks::fingerprint(
                    found.cause,
                    found.index,
                    &timings.timings,
                ),
            };
            // `None`: the traveller dismissed this one, or the journey is
            // gone; no banner.
            journey_breaks::upsert_open(pool, journey_id, user_id, &judged, &detected, false)
                .await
                .map(|opened| opened.map(|(row, _)| row))
        } else {
            // Healthy: a dismissed break the leg has recovered from no
            // longer holds a repeat back either.
            let open_id = open.as_ref().map(|row| row.id);
            journey_breaks::plan_works(pool, journey_id, user_id, &judged, open_id)
                .await
                .map(|_| None)
        };
        match written {
            Ok(now_open) => open = now_open,
            // The plan is being changed: the break as read above.
            Err(err) if err.is::<crate::unavailable::RowBusy>() => {}
            // It has changed since the page read it: the break it has now.
            Err(err) if err.is::<PlanChanged>() => {
                open = journey_breaks::open_break(pool, journey_id).await?;
            }
            Err(err) => return Err(err),
        }
    }
    let summary = journey_revisions::summary(pool, journey_id).await?;
    let mut replaces = HashMap::new();
    for id in &summary.new_leg_ids {
        replaces.insert(*id, summary.replaced_leg_ids.clone());
    }
    let suggestions_muted = match owner_user_id {
        Some(_) => Some(journey_breaks::suggestions_muted(pool, journey_id).await?),
        None => None,
    };
    let operator_filter = match owner_user_id {
        Some(_) => crate::data::journey_operator_filter::load(pool, journey_id).await?,
        None => None,
    };
    Ok(DetailExtras {
        open_break: open
            .as_ref()
            .map(|row| OpenBreakSummary::from_row(row, now, owner_user_id.is_some())),
        revision_count: summary.revision_count,
        suggestions_muted,
        operator_filter,
        replaces,
    })
}

// ---------------------------------------------------------------------------
// Routes
// ---------------------------------------------------------------------------

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct AlternativesParams {
    cause: Option<AskCause>,
    /// Where to search from instead of the leg's boarding station: a
    /// station CRS (additive, DS-534).
    from: Option<String>,
}

/// The cause and fault a request plans with: an open break's when it is on
/// this leg, else the asked cause's.
fn plan_cause(ask: AskCause, open: Option<&BreakRow>, leg_id: i64) -> (String, String) {
    if let Some(open) = open.filter(|b| b.trigger_leg_id == Some(leg_id)) {
        return (open.cause.clone(), open.fault.clone());
    }
    match ask {
        AskCause::Missed => ("user_missed".to_string(), "user".to_string()),
        AskCause::Cancelled => ("cancelled".to_string(), "operator".to_string()),
        AskCause::Connection => ("connection_missed".to_string(), "operator".to_string()),
        AskCause::Choice => ("user_choice".to_string(), "none".to_string()),
    }
}

/// `api_journey_missed_total{state}`: a train the traveller said they missed
/// and then took another for (`POST .../replace` with `cause: missed`), by
/// what the train had done when they said so, for judging the feature and
/// for audit: `before_departure`, `departed` (left, not yet at its
/// destination) or `arrived` (ran to the leg's alighting station).
pub(crate) const MISSED_METRIC: &str = "api_journey_missed_total";

/// The `state` labels of [`MISSED_METRIC`].
const MISSED_STATES: [&str; 3] = ["before_departure", "departed", "arrived"];

/// Registers [`MISSED_METRIC`] at 0 at startup, so an alert's `increase()`
/// sees the first one after a restart.
pub fn register_metrics() {
    metrics::counter!(ds_runtime::metrics::metric_name(
        "api_journey_connection_held_total"
    ))
    .increment(0);
    for state in MISSED_STATES {
        metrics::counter!(ds_runtime::metrics::metric_name(MISSED_METRIC), "state" => state)
            .increment(0);
    }
}

/// What train leg `index` had done at `analysis.now`, as a
/// [`MISSED_STATES`] label. A leg with no live timing (a pinned leg with
/// no train yet) has not left as far as DS knows.
fn missed_state_of(analysis: &Analysis, index: usize) -> &'static str {
    let facts = analysis.leg_facts(index);
    if facts.arrived {
        "arrived"
    } else if facts.departed {
        "departed"
    } else {
        "before_departure"
    }
}

/// Who is at fault for missing train leg `index` (§4.2, §14 Q5): the
/// railway when the change onto it no longer works on live times, else the
/// traveller. A first leg has no change onto it, so it is always the
/// traveller's.
fn missed_fault(analysis: &Analysis, index: usize) -> &'static str {
    let connection_onto = analysis
        .timings
        .as_ref()
        .and_then(|t| t.connections.get(index).cloned().flatten());
    journey_breaks::user_missed_fault(connection_onto.as_ref())
}

/// `GET /Journeys/{id}/legs/{legId}/alternatives?cause=missed|cancelled|connection|choice&from=CRS`:
/// ranked alternatives from one train leg, live, whatever the leg's
/// `windowSearched` (§7). Not stored, and never opens a break: "I missed
/// this train" shows these, and only taking one (`.../replace` with
/// `cause: missed`) records the leg as missed. Opening the sheet to look is
/// not saying the train was missed. `from` searches from that station
/// instead of the leg's boarding station (400 for a code that is not a
/// station); the set's `leg` says what the train had done.
async fn get_alternatives(
    State(app): State<App>,
    user: AuthenticatedUser,
    JourneyId(journey_id): JourneyId,
    LegId(leg_id): LegId,
    Query(params): Query<AlternativesParams>,
) -> Response {
    render(
        async {
            require_owner(&app, journey_id, &user.id).await?;
            let now = now_utc();
            let analysis = analyse(&app, journey_id, now)
                .await
                .map_err(internal("read journey"))?;
            let index = analysis
                .legs
                .iter()
                .position(|leg| leg.id == leg_id)
                .ok_or_else(not_found)?;
            let open = journey_breaks::open_break(&app.database, journey_id)
                .await
                .map_err(internal("read break"))?;
            let on_leg = open
                .as_ref()
                .is_some_and(|b| b.trigger_leg_id == Some(leg_id));
            let ask = params.cause.unwrap_or(AskCause::Choice);
            // "I missed this train", cancelled and a missed connection are
            // judged by the miss window, not by the train's arrival: a
            // missed train very often runs on to its destination without
            // the traveller. "Choose another train" keeps the arrival
            // freeze.
            if let Some(refusal) = leg_refusal(&analysis, index, ask, on_leg) {
                return Err(refusal);
            }
            let from = match params.from.as_deref() {
                None => None,
                Some(text) => Some(validate_from(&app, text).await?),
            };
            let (cause, mut fault) = plan_cause(ask, open.as_ref(), leg_id);
            if !on_leg && ask == AskCause::Missed {
                fault = missed_fault(&analysis, index).to_string();
            }
            let fingerprint = open
                .as_ref()
                .filter(|b| b.trigger_leg_id == Some(leg_id))
                .map(|b| b.fingerprint.clone())
                .unwrap_or_default();
            let mut set = plan_suggestions(
                &app,
                journey_id,
                &analysis,
                index,
                &cause,
                &fault,
                &fingerprint,
                ReplanSlot::Request,
                from,
            )
            .await?;
            set.leg = Some(analysis.leg_facts(index));
            fill_leg_public_ids(&app, &mut set).await;
            Ok(Json(set).into_response())
        }
        .await,
    )
}

/// `?from=` as a station CRS: three letters (400 with the usual copy
/// otherwise) and a station DS knows (400 otherwise).
async fn validate_from(app: &App, text: &str) -> Result<String, RouteError> {
    let crs = text.trim().to_ascii_uppercase();
    if crs.len() != 3 || !crs.bytes().all(|b| b.is_ascii_uppercase()) {
        return Err(RouteError::coded(
            StatusCode::BAD_REQUEST,
            "invalid_station",
            "Enter a valid station. Station codes are three letters, like WOK or EUS.",
        ));
    }
    let known: bool = sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM stations WHERE TRIM(crs) = $1) \
             OR EXISTS (SELECT 1 FROM tiploc_crs WHERE TRIM(crs) = $1)",
    )
    .bind(&crs)
    .fetch_one(&app.database)
    .await
    .map_err(|err| internal("check the station")(err.into()))?;
    if known {
        Ok(crs)
    } else {
        Err(RouteError::coded(
            StatusCode::BAD_REQUEST,
            "invalid_station",
            "We don't recognise that station.",
        ))
    }
}

/// Why leg `index` cannot be replanned for `ask`, if it cannot: `409
/// leg_travelled` for a free choice once its train has arrived, `409
/// miss_window_closed` for any other cause (or with a break open on the
/// leg) once its window has closed.
fn leg_refusal(
    analysis: &Analysis,
    index: usize,
    ask: AskCause,
    break_on_leg: bool,
) -> Option<RouteError> {
    if ask == AskCause::Choice && !break_on_leg {
        analysis.facts[index].travelled.then(leg_travelled)
    } else {
        (!journey_breaks::miss_window_open(analysis.legs[index].service_date, analysis.now))
            .then(miss_window_closed)
    }
}

pub(crate) fn miss_window_closed() -> RouteError {
    RouteError::coded(
        StatusCode::CONFLICT,
        "miss_window_closed",
        "It's too late to change this journey.",
    )
}

fn leg_travelled() -> RouteError {
    RouteError::coded(
        StatusCode::CONFLICT,
        "leg_travelled",
        "This leg is already travelled.",
    )
}

/// A break with its suggestions, as the break routes answer.
#[derive(Debug, Serialize, ts_rs::TS)]
#[serde(rename_all = "camelCase")]
pub(crate) struct BreakResponse {
    // Deprecated (DS-534): use `public_id`.
    id: i64,
    // The break's opaque id.
    public_id: String,
    // Deprecated (DS-534): use `journey_public_id`.
    journey_id: i64,
    // The journey's opaque id.
    journey_public_id: String,
    #[ts(as = "crate::ts_values::BreakCause")]
    cause: String,
    #[ts(as = "crate::ts_values::BreakFault")]
    fault: String,
    severity: i16,
    #[ts(as = "crate::ts_values::BreakStatus")]
    status: String,
    // Deprecated (DS-534): use `trigger_leg_public_id`.
    trigger_leg_id: Option<i64>,
    // The trigger leg's opaque id; `null` with it.
    trigger_leg_public_id: Option<String>,
    detected_at: DateTime<Utc>,
    #[ts(as = "Option<crate::ts_values::BreakOpenedVia>")]
    opened_via: Option<String>,
    /// Why the fault is what it is, when the data overrode the traveller
    /// (§14 Q5): "Your earlier train was late, so this counts as a missed
    /// connection."
    fault_note: Option<&'static str>,
    suggestions: Option<SuggestionSet>,
    stale: bool,
}

impl BreakResponse {
    fn from_row(row: BreakRow, now: DateTime<Utc>) -> Self {
        let set: Option<SuggestionSet> = row
            .suggestions
            .clone()
            .and_then(|value| serde_json::from_value(value).ok());
        let stale = set
            .as_ref()
            .is_none_or(|set| set.is_stale(&row.fingerprint, now));
        let suggestions = set.map(|mut set| {
            set.stale = stale;
            set
        });
        Self {
            fault_note: (row.cause == "user_missed" && row.fault == "operator")
                .then_some("Your earlier train was late, so this counts as a missed connection."),
            id: row.id,
            public_id: row.public_id,
            journey_id: row.journey_id,
            journey_public_id: row.journey_public_id,
            cause: row.cause,
            fault: row.fault,
            severity: row.severity,
            status: row.status,
            trigger_leg_id: row.trigger_leg_id,
            trigger_leg_public_id: row.trigger_leg_public_id,
            detected_at: row.detected_at,
            opened_via: row.opened_via,
            suggestions,
            stale,
        }
    }

    /// Fills the suggestions' leg opaque ids (a stored set carries none).
    /// Best effort: if the lookup fails they stay empty and the numeric ids
    /// still answer.
    async fn with_leg_public_ids(mut self, app: &App) -> Self {
        if let Some(set) = &mut self.suggestions {
            fill_leg_public_ids(app, set).await;
        }
        self
    }
}

/// [`SuggestionSet::fill_leg_public_ids`], best effort: if the lookup fails
/// the opaque ids stay empty and the numeric ids still answer.
async fn fill_leg_public_ids(app: &App, set: &mut SuggestionSet) {
    if let Err(err) = set.fill_leg_public_ids(&app.database).await {
        tracing::warn!(error = ?err, "could not read the suggestions' leg public ids");
    }
}

/// Plans `row`'s suggestions now and stores them on it (raising its
/// severity to what they show, §6.2). Returns the updated row.
pub(crate) async fn replan_break(
    app: &App,
    row: &BreakRow,
    analysis: &Analysis,
    slot: ReplanSlot,
) -> Result<BreakRow, RouteError> {
    let index = row
        .trigger_leg_id
        .and_then(|id| analysis.legs.iter().position(|leg| leg.id == id))
        .ok_or_else(|| {
            RouteError::coded(
                StatusCode::CONFLICT,
                "break_gone",
                "This journey has changed since; reload it.",
            )
        })?;
    let set = plan_suggestions(
        app,
        row.journey_id,
        analysis,
        index,
        &row.cause,
        &row.fault,
        &row.fingerprint,
        slot,
        None,
    )
    .await?;
    let cause = Cause::parse(&row.cause).unwrap_or(Cause::ConnectionMissed);
    let severity = journey_breaks::severity(cause, set.best_delay());
    let value =
        serde_json::to_value(&set).map_err(|err| internal("encode suggestions")(err.into()))?;
    journey_breaks::store_suggestions(&app.database, row.id, row.trigger_leg_id, &value, severity)
        .await
        .map_err(internal("store suggestions"))?;
    journey_breaks::get_break(&app.database, row.journey_id, row.id)
        .await
        .map_err(internal("read break"))?
        .ok_or_else(not_found)
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct CurrentBreakParams {
    src: Option<String>,
}

/// `GET /Journeys/{id}/breaks/current[?src=push]`: the open break with its
/// stored suggestions (rendered at once, dimmed while `stale`, §5.4) and
/// `stale`. Stamps `opened_at` once, `opened_via` `push` with `src=push`
/// (the deep link), else `in_app`. 404 with none open.
async fn get_current_break(
    State(app): State<App>,
    user: AuthenticatedUser,
    JourneyId(journey_id): JourneyId,
    Query(params): Query<CurrentBreakParams>,
) -> Response {
    render(
        async {
            require_owner(&app, journey_id, &user.id).await?;
            let row = journey_breaks::open_break(&app.database, journey_id)
                .await
                .map_err(internal("read break"))?
                .ok_or_else(|| {
                    RouteError::coded(StatusCode::NOT_FOUND, "no_break", "Nothing has broken.")
                })?;
            let via = if params.src.as_deref() == Some("push") {
                "push"
            } else {
                "in_app"
            };
            if journey_breaks::stamp_opened(&app.database, row.id, via)
                .await
                .map_err(internal("stamp break"))?
            {
                metrics::counter!(
                    ds_runtime::metrics::metric_name("api_journey_break_opened_total"),
                    "via" => via
                )
                .increment(1);
            }
            Ok(Json(
                BreakResponse::from_row(row, now_utc())
                    .with_leg_public_ids(&app)
                    .await,
            )
            .into_response())
        }
        .await,
    )
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct DismissBody {
    reason: String,
}

/// `POST /Journeys/{id}/breaks/{breakId}/dismiss` `{reason: willMakeIt |
/// notTravelling | other}`. 204; 404 when it is not this journey's open
/// break.
async fn post_dismiss(
    State(app): State<App>,
    user: AuthenticatedUser,
    JourneyId(journey_id): JourneyId,
    BreakId(break_id): BreakId,
    Json(body): Json<DismissBody>,
) -> Response {
    render(
        async {
            if !["willMakeIt", "notTravelling", "other"].contains(&body.reason.as_str()) {
                return Err(RouteError::coded(
                    StatusCode::BAD_REQUEST,
                    "bad_request",
                    "reason must be willMakeIt, notTravelling or other.",
                ));
            }
            require_owner(&app, journey_id, &user.id).await?;
            journey_breaks::get_break(&app.database, journey_id, break_id)
                .await
                .map_err(internal("read break"))?
                .filter(|row| row.status == "open")
                .ok_or_else(not_found)?;
            let mut conn = app
                .database
                .acquire()
                .await
                .map_err(|err| internal("dismiss break")(err.into()))?;
            journey_breaks::resolve_for_owner(
                &mut conn,
                break_id,
                &user.id,
                "dismissed",
                Some(&body.reason),
            )
            .await
            .map_err(internal("dismiss break"))?;
            Ok(StatusCode::NO_CONTENT.into_response())
        }
        .await,
    )
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct PreviewBody {
    /// The break's `publicId`, or its deprecated numeric `id` (DS-534).
    break_id: Option<crate::data::public_id::BreakRef>,
    /// The leg's `publicId`, or its deprecated numeric `id` (DS-534).
    from_leg_id: Option<crate::data::public_id::LegRef>,
}

/// `POST /Journeys/{id}/replan/preview` `{breakId?, fromLegId?}`: plans the
/// open break's suggestions now and stores them on it (the page calls this
/// when stored ones are stale). With no open break, `fromLegId` plans a
/// free choice from that leg, not stored. Rate-limited like `/Trips/plan`.
async fn post_preview(
    State(app): State<App>,
    user: AuthenticatedUser,
    JourneyId(journey_id): JourneyId,
    Json(body): Json<PreviewBody>,
) -> Response {
    render(
        async {
            require_owner(&app, journey_id, &user.id).await?;
            let now = now_utc();
            let analysis = analyse(&app, journey_id, now)
                .await
                .map_err(internal("read journey"))?;
            let open = journey_breaks::open_break(&app.database, journey_id)
                .await
                .map_err(internal("read break"))?;
            let from_leg_id = match &body.from_leg_id {
                Some(from) => Some(
                    from.resolve(&app.database)
                        .await
                        .map_err(|err| internal("resolve the leg")(err.into()))?,
                ),
                None => None,
            };
            let break_id = match &body.break_id {
                Some(named) => Some(
                    named
                        .resolve(&app.database)
                        .await
                        .map_err(|err| internal("resolve the break")(err.into()))?,
                ),
                None => None,
            };
            match (open, break_id, from_leg_id) {
                (Some(row), Some(id), _) if row.id == id => {
                    let row = replan_break(&app, &row, &analysis, ReplanSlot::Request).await?;
                    Ok(Json(
                        BreakResponse::from_row(row, now)
                            .with_leg_public_ids(&app)
                            .await,
                    )
                    .into_response())
                }
                (Some(row), None, from) if from.is_none() || from == row.trigger_leg_id => {
                    let row = replan_break(&app, &row, &analysis, ReplanSlot::Request).await?;
                    Ok(Json(
                        BreakResponse::from_row(row, now)
                            .with_leg_public_ids(&app)
                            .await,
                    )
                    .into_response())
                }
                (_, Some(_), _) => Err(RouteError::coded(
                    StatusCode::CONFLICT,
                    "break_gone",
                    "That break is no longer open; reload the journey.",
                )),
                (_, None, Some(leg_id)) => {
                    let index = analysis
                        .legs
                        .iter()
                        .position(|leg| leg.id == leg_id)
                        .ok_or_else(not_found)?;
                    let mut set = plan_suggestions(
                        &app,
                        journey_id,
                        &analysis,
                        index,
                        "user_choice",
                        "none",
                        "",
                        ReplanSlot::Request,
                        None,
                    )
                    .await?;
                    fill_leg_public_ids(&app, &mut set).await;
                    Ok(Json(set).into_response())
                }
                (_, None, None) => Err(RouteError::coded(
                    StatusCode::BAD_REQUEST,
                    "bad_request",
                    "Give a breakId or a fromLegId.",
                )),
            }
        }
        .await,
    )
}

/// `POST /Journeys/{id}/replan/accept`'s body.
#[derive(Debug, Deserialize, ts_rs::TS)]
#[ts(rename = "AcceptSuggestionRequest", optional_fields = nullable)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct AcceptBody {
    // The break's `publicId`, or its deprecated numeric `id` (DS-534).
    #[ts(type = "number | string")]
    break_id: crate::data::public_id::BreakRef,
    suggestion_id: String,
    /// The suggestions' fingerprint the page showed.
    #[serde(default)]
    fingerprint: Option<String>,
}

/// What an `Idempotency-Key` on an accept hashes: the request with
/// `breakId` as the internal id it resolved to, so a retry that names the
/// break in the other form hashes the same, and a numeric request hashes
/// exactly as it did before public ids (same fields, same order). A break
/// row is never deleted, so a retried `b_` id still resolves after the
/// accept went through.
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct AcceptHashBody<'a> {
    break_id: i64,
    suggestion_id: &'a str,
    fingerprint: Option<&'a str>,
}

/// The `Idempotency-Key` header and the request's hash. Keys are the
/// user's, across routes and journeys, so `request` names the route and its
/// path ids as well as the body (review J5: the same key sent to another
/// journey replayed the first journey's answer and changed nothing).
pub(crate) fn idempotency(
    headers: &HeaderMap,
    request: &impl Serialize,
) -> Result<Option<(String, String)>, RouteError> {
    let key = crate::routes::idempotency::key_of(headers).map_err(|message| {
        RouteError::coded(StatusCode::BAD_REQUEST, "idempotency_key_required", message)
    })?;
    let Some(key) = key else {
        return Ok(None);
    };
    let hash = crate::routes::idempotency::hash(request)
        .map_err(|err| internal("hash request")(err.into()))?;
    Ok(Some((key, hash)))
}

/// The answer the same request with this key had, if it went through: a
/// retry gets it before any check, as the first request changed what they
/// look at. Call it once the journey is known to be the caller's.
async fn first_answer(
    app: &App,
    user_id: &str,
    idempotency: Option<&(String, String)>,
) -> Result<Option<Response>, RouteError> {
    let Some((key, hash)) = idempotency else {
        return Ok(None);
    };
    Ok(journey_replace::replay(&app.database, user_id, key, hash)
        .await
        .map_err(internal("replay the first answer"))?
        .map(|value| Json(value).into_response()))
}

/// `answer`, unless it refuses a retry only because the first request went
/// through since [`first_answer`] looked: then the first's answer.
async fn or_first_answer(
    app: &App,
    user_id: &str,
    idempotency: Option<&(String, String)>,
    answer: Result<Response, RouteError>,
) -> Result<Response, RouteError> {
    match answer {
        Err(refused) => first_answer(app, user_id, idempotency)
            .await?
            .ok_or(refused),
        answer => answer,
    }
}

/// The answer to a replacement: 200 with a `ReplaceResponse`, or the
/// errors every replacement shares.
pub(crate) fn replaced_response(outcome: Replaced) -> Result<Response, RouteError> {
    match outcome {
        Replaced::Done { response, .. } => Ok(Json(response).into_response()),
        Replaced::Replay(value) => Ok(Json(value).into_response()),
        Replaced::NotFound => Err(not_found()),
        Replaced::BadRange => Err(RouteError::coded(
            StatusCode::BAD_REQUEST,
            "bad_request",
            "throughLegId comes before the leg being replaced.",
        )),
        Replaced::Travelled => Err(leg_travelled()),
        Replaced::MissWindowClosed => Err(miss_window_closed()),
        Replaced::AtCap => Err(RouteError::coded(
            StatusCode::BAD_REQUEST,
            "too_many_legs",
            format!(
                "A journey has at most {} legs.",
                journeys::MAX_LEGS_PER_JOURNEY
            ),
        )),
        Replaced::IdempotencyConflict => Err(RouteError::coded(
            StatusCode::CONFLICT,
            "idempotency_conflict",
            "This Idempotency-Key was already used for a different request.",
        )),
        Replaced::Changed => Err(RouteError::coded(
            StatusCode::CONFLICT,
            "plan_changed",
            "This journey's plan changed; reload the journey.",
        )),
    }
}

/// The trains of `suggestion`, found or created as shared `trains` rows.
async fn suggestion_trains(
    app: &App,
    suggestion: &Suggestion,
) -> Result<HashMap<(String, NaiveDate), i64>, RouteError> {
    let mut found = HashMap::new();
    for (uid, date) in suggestion.train_key() {
        let id = crate::data::trains::find_or_create_train(&app.database, &uid, date)
            .await
            .map_err(internal("find or create train"))?;
        found.insert((uid, date), id);
    }
    Ok(found)
}

/// `409 suggestion_stale` with the fresh suggestions in the body.
async fn stale_response(app: &App, row: BreakRow, now: DateTime<Utc>) -> Response {
    metrics::counter!(ds_runtime::metrics::metric_name(
        "api_journey_replan_stale_total"
    ))
    .increment(1);
    let mut response = SuggestionStaleResponse::new(row, now);
    response.break_ = response.break_.with_leg_public_ids(app).await;
    (StatusCode::CONFLICT, Json(response)).into_response()
}

/// The body of `409 suggestion_stale`: the coded error, with the break's
/// fresh suggestions.
#[derive(Debug, Serialize, ts_rs::TS)]
pub(crate) struct SuggestionStaleResponse {
    #[ts(type = "\"suggestion_stale\"")]
    error: &'static str,
    message: &'static str,
    #[serde(rename = "break")]
    break_: BreakResponse,
}

impl SuggestionStaleResponse {
    fn new(row: BreakRow, now: DateTime<Utc>) -> Self {
        Self {
            error: "suggestion_stale",
            message: "That train no longer works. Here are the latest options.",
            break_: BreakResponse::from_row(row, now),
        }
    }
}

/// `POST /Journeys/{id}/replan/accept` `{breakId, suggestionId, fingerprint}`
/// (optional `Idempotency-Key`): takes one suggestion (§4.4). When the
/// stored suggestions are stale they are planned again first; the chosen
/// one is found again by its trains, else `409 suggestion_stale` with the
/// fresh list. The booked plan is kept as a revision; the answer names the
/// revision to Undo to.
#[expect(
    clippy::too_many_lines,
    reason = "long but linear: check, re-plan if stale, replace, count"
)]
async fn post_accept(
    State(app): State<App>,
    user: AuthenticatedUser,
    JourneyId(journey_id): JourneyId,
    headers: HeaderMap,
    Json(body): Json<AcceptBody>,
) -> Response {
    let named = async {
        let break_id = body
            .break_id
            .resolve(&app.database)
            .await
            .map_err(|err| internal("resolve the break")(err.into()))?;
        let idempotency = idempotency(
            &headers,
            &(
                "accept",
                journey_id,
                AcceptHashBody {
                    break_id,
                    suggestion_id: &body.suggestion_id,
                    fingerprint: body.fingerprint.as_deref(),
                },
            ),
        )?;
        Ok::<_, RouteError>((break_id, idempotency))
    }
    .await;
    let (break_id, idempotency) = match named {
        Ok(named) => named,
        Err(err) => return render(Err(err)),
    };
    let answer = async {
        require_owner(&app, journey_id, &user.id).await?;
        // Before the break: the first accept closed it, and an Undo may
        // have opened it again since.
        if let Some(first) = first_answer(&app, &user.id, idempotency.as_ref()).await? {
            return Ok(first);
        }
        let now = now_utc();
        let row = journey_breaks::get_break(&app.database, journey_id, break_id)
            .await
            .map_err(internal("read break"))?
            .ok_or_else(not_found)?;
        if row.status != "open" {
            return Err(RouteError::coded(
                StatusCode::CONFLICT,
                "break_gone",
                "That break is no longer open; reload the journey.",
            ));
        }
        let stored: Option<SuggestionSet> = row
            .suggestions
            .clone()
            .and_then(|value| serde_json::from_value(value).ok());
        let chosen = stored
            .as_ref()
            .and_then(|set| set.suggestions.iter().find(|s| s.id == body.suggestion_id))
            .cloned();
        let Some(chosen) = chosen else {
            return Err(RouteError::coded(
                StatusCode::NOT_FOUND,
                "not_found",
                "No such suggestion; reload the journey.",
            ));
        };
        let fresh_enough = stored.as_ref().is_some_and(|set| {
            !set.is_stale(&row.fingerprint, now)
                && body
                    .fingerprint
                    .as_ref()
                    .is_none_or(|f| *f == set.fingerprint)
        }) && chosen
            .first_train_departure()
            .is_none_or(|departure| departure >= now - Duration::minutes(1));
        // The leg the replacement starts from comes with the set the
        // chosen suggestion came from: a re-plan follows the break's
        // trigger as it is now (review J6: the stored set's could be
        // an earlier leg's).
        let (row, chosen, rank, from_leg_id) = if fresh_enough {
            let rank = stored
                .as_ref()
                .and_then(|set| set.suggestions.iter().position(|s| s.id == chosen.id))
                .unwrap_or(0);
            let from_leg_id = stored
                .as_ref()
                .map_or(row.trigger_leg_id.unwrap_or_default(), |set| {
                    set.from_leg_id
                });
            (row, chosen, rank, from_leg_id)
        } else {
            let analysis = analyse(&app, journey_id, now)
                .await
                .map_err(internal("read journey"))?;
            let row = replan_break(&app, &row, &analysis, ReplanSlot::Request).await?;
            let fresh: Option<SuggestionSet> = row
                .suggestions
                .clone()
                .and_then(|value| serde_json::from_value(value).ok());
            let key = chosen.train_key();
            let found = fresh.as_ref().and_then(|set| {
                set.suggestions
                    .iter()
                    .position(|s| s.train_key() == key)
                    .map(|rank| (set.suggestions[rank].clone(), rank, set.from_leg_id))
            });
            let Some((suggestion, rank, from_leg_id)) = found else {
                // Or the first request went through meanwhile.
                let first = first_answer(&app, &user.id, idempotency.as_ref()).await?;
                return Ok(match first {
                    Some(first) => first,
                    None => stale_response(&app, row, now).await,
                });
            };
            (row, suggestion, rank, from_leg_id)
        };
        let trains = suggestion_trains(&app, &chosen).await?;
        let Some(new_legs) = chosen.itinerary_legs(&trains) else {
            return Err(internal("resolve suggestion legs")(anyhow::anyhow!(
                "a suggestion train was not resolved"
            )));
        };
        let cause = Cause::parse(&row.cause).unwrap_or(Cause::ConnectionMissed);
        let outcome = journey_replace::replace(
            &app.database,
            &Replacement {
                journey_id,
                user_id: &user.id,
                from_leg_id,
                through_leg_id: Some(chosen.through_leg_id),
                legs: &new_legs,
                meta: RevisionMeta {
                    reason: Reason::Replace,
                    cause: Some(row.cause.clone()),
                    fault: row.fault.clone(),
                    break_id: Some(row.id),
                    reverts_to: None,
                    moved: false,
                    actor: "owner",
                },
                trigger_fate: cause.trigger_fate(),
                now,
                idempotency: idempotency
                    .as_ref()
                    .map(|(key, hash)| (key.as_str(), hash.as_str())),
                freeze: Freeze::MissWindow,
                regular: None,
                moved: None,
                reopen_break_id: None,
            },
        )
        .await
        .map_err(internal("replace legs"))?;
        if matches!(outcome, Replaced::Done { .. }) {
            let pick = chosen
                .picks
                .first()
                .map_or("more", |pick| pick.metric_label());
            let fit = chosen.fit.map_or("none", |fit| match fit {
                alternative_ranking::Fit::Covered => "covered",
                alternative_ranking::Fit::CoveredIfCancelled => "covered_if_cancelled",
                alternative_ranking::Fit::Check => "check",
                alternative_ranking::Fit::LikelyNewTicket => "likely_new_ticket",
            });
            metrics::counter!(
                ds_runtime::metrics::metric_name("api_journey_replan_accepted_total"),
                "via" => row.opened_via.clone().unwrap_or_else(|| "in_app".to_string()),
                "rank" => match rank { 0 => "1", 1 => "2", 2 => "3", _ => "more" },
                "pick" => pick,
                "fit" => fit
            )
            .increment(1);
        }
        replaced_response(outcome)
    }
    .await;
    render(or_first_answer(&app, &user.id, idempotency.as_ref(), answer).await)
}

/// `POST /Journeys/{id}/legs/{legId}/replace`'s body.
#[derive(Debug, Deserialize, ts_rs::TS)]
#[ts(rename = "ReplaceRequest", optional_fields = nullable)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct ReplaceBody {
    cause: AskCause,
    legs: Vec<crate::routes::journey_itinerary::ItineraryLegRequest>,
    // The last leg replaced: its `publicId`, or its deprecated numeric
    // `id` (DS-534).
    #[serde(default)]
    #[ts(type = "number | string | null", optional = nullable)]
    through_leg_id: Option<crate::data::public_id::LegRef>,
}

/// What an `Idempotency-Key` on a replace hashes: the request with
/// `throughLegId` as the internal id it resolved to, so a retry that names
/// the leg in the other form hashes the same (and a numeric request hashes
/// as it did before public ids).
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct ReplaceHashBody<'a> {
    cause: AskCause,
    legs: &'a [crate::routes::journey_itinerary::ItineraryLegRequest],
    through_leg_id: Option<i64>,
}

/// The leg ids of a replace, settled for hashing under its
/// `Idempotency-Key` (DS-534).
///
/// A replace deletes the legs it replaces. A retry that names one by its
/// `l_` id (in the path or as `throughLegId`) after the first request went
/// through finds no row, so the id resolves to nothing and the retry would
/// hash as a different request: a 409 instead of the replay. The first
/// request stored each replaced leg's opaque id beside its internal id
/// with its response ([`journey_replace::replaced_legs`]); an id that
/// resolved to nothing is looked up there, and so hashes as the internal id
/// the first request hashed. With no key, or an id the key never replaced,
/// the ids are returned as resolved.
async fn replaced_by_this_key(
    app: &App,
    user_id: &str,
    headers: &HeaderMap,
    (leg_id, raw_leg_id): (i64, &str),
    (through_leg_id, through_ref): (Option<i64>, Option<&crate::data::public_id::LegRef>),
) -> Result<(i64, Option<i64>), RouteError> {
    use crate::data::public_id::{NO_SUCH_ROW, PublicRef};

    let leg_is_gone = leg_id == NO_SUCH_ROW;
    let through_is_gone = through_leg_id == Some(NO_SUCH_ROW);
    let key = headers
        .get("idempotency-key")
        .and_then(|value| value.to_str().ok())
        .map(str::trim)
        .filter(|key| !key.is_empty());
    let Some(key) = key.filter(|_| leg_is_gone || through_is_gone) else {
        return Ok((leg_id, through_leg_id));
    };
    let replaced = journey_replace::replaced_legs(&app.database, user_id, key)
        .await
        .map_err(internal("read the replaced legs"))?;
    let leg_id = if leg_is_gone {
        replaced.get(raw_leg_id).copied().unwrap_or(leg_id)
    } else {
        leg_id
    };
    let through_leg_id = match (through_leg_id, through_ref) {
        (Some(NO_SUCH_ROW), Some(PublicRef::Public(public_id, _))) => {
            Some(replaced.get(public_id).copied().unwrap_or(NO_SUCH_ROW))
        }
        (through, _) => through,
    };
    Ok((leg_id, through_leg_id))
}

/// `POST /Journeys/{id}/legs/{legId}/replace` `{cause, legs, throughLegId?}`
/// (optional `Idempotency-Key`): replaces the leg (through `throughLegId`)
/// with `legs`, each as `POST /Journeys/itinerary` takes them. With a break
/// open on the leg, it is taken as that break's alternative; otherwise it
/// is the traveller's own choice (§4.2's `user_choice`), which just updates
/// the booked plan while the journey is planned in advance (§4.3).
#[expect(
    clippy::too_many_lines,
    reason = "long but linear: read, check, replace, answer"
)]
async fn post_replace(
    State(app): State<App>,
    user: AuthenticatedUser,
    JourneyId(journey_id): JourneyId,
    LegId(leg_id): LegId,
    Path(LegParam { leg_id: raw_leg_id }): Path<LegParam>,
    headers: HeaderMap,
    Json(body): Json<ReplaceBody>,
) -> Response {
    let idempotency = async {
        let through_leg_id = match &body.through_leg_id {
            Some(through) => Some(
                through
                    .resolve(&app.database)
                    .await
                    .map_err(|err| internal("resolve the through leg")(err.into()))?,
            ),
            None => None,
        };
        let (leg_id, through_leg_id) = replaced_by_this_key(
            &app,
            &user.id,
            &headers,
            (leg_id, &raw_leg_id),
            (through_leg_id, body.through_leg_id.as_ref()),
        )
        .await?;
        let key = idempotency(
            &headers,
            &(
                "replace",
                journey_id,
                leg_id,
                ReplaceHashBody {
                    cause: body.cause,
                    legs: &body.legs,
                    through_leg_id,
                },
            ),
        )?;
        Ok::<_, RouteError>((key, leg_id, through_leg_id))
    }
    .await;
    let (idempotency, leg_id, through_leg_id) = match idempotency {
        Ok(settled) => settled,
        Err(err) => return render(Err(err)),
    };
    let answer = async {
        require_owner(&app, journey_id, &user.id).await?;
        if let Some(first) = first_answer(&app, &user.id, idempotency.as_ref()).await? {
            return Ok(first);
        }
        if body.legs.is_empty()
            || i64::try_from(body.legs.len()).unwrap_or(i64::MAX) > journeys::MAX_LEGS_PER_JOURNEY
        {
            return Err(RouteError::coded(
                StatusCode::BAD_REQUEST,
                "invalid_itinerary",
                format!(
                    "Replace with between 1 and {} legs.",
                    journeys::MAX_LEGS_PER_JOURNEY
                ),
            ));
        }
        let today = crate::routes::london_today();
        let mut valid = Vec::with_capacity(body.legs.len());
        for leg in &body.legs {
            valid.push(crate::routes::journey_itinerary::validate_leg(leg, today)?);
        }
        crate::routes::journey_itinerary::check_legs_call(&app, &mut valid).await?;
        let resolved = crate::routes::journey_itinerary::resolve_legs(&app, &valid).await?;
        let open = journey_breaks::open_break(&app.database, journey_id)
            .await
            .map_err(internal("read break"))?
            .filter(|row| row.trigger_leg_id == Some(leg_id));
        let freeze = if open.is_none() && body.cause == AskCause::Choice {
            Freeze::Arrived
        } else {
            Freeze::MissWindow
        };
        let mut missed_state = None;
        let (meta, fate) = if let Some(row) = &open {
            (
                RevisionMeta {
                    reason: Reason::Replace,
                    cause: Some(row.cause.clone()),
                    fault: row.fault.clone(),
                    break_id: Some(row.id),
                    reverts_to: None,
                    moved: false,
                    actor: "owner",
                },
                Cause::parse(&row.cause).map_or("not_used", Cause::trigger_fate),
            )
        } else {
            let (cause, fault) = plan_cause(body.cause, None, leg_id);
            let fault = if body.cause == AskCause::Missed {
                // Taking another train after "I missed this train" is
                // what records the leg as missed; the data decides
                // whose fault it was, as for a break (§4.2).
                let analysis = analyse(&app, journey_id, now_utc())
                    .await
                    .map_err(internal("read journey"))?;
                let index = analysis
                    .legs
                    .iter()
                    .position(|leg| leg.id == leg_id)
                    .ok_or_else(not_found)?;
                missed_state = Some(missed_state_of(&analysis, index));
                missed_fault(&analysis, index).to_string()
            } else if fault == "user" {
                fault
            } else {
                "none".to_string()
            };
            let fate = match body.cause {
                AskCause::Missed | AskCause::Connection => "missed",
                AskCause::Cancelled => "cancelled",
                AskCause::Choice => "not_used",
            };
            (
                RevisionMeta {
                    reason: Reason::Replace,
                    cause: Some(if cause == "user_missed" || cause == "user_choice" {
                        cause
                    } else {
                        // A cause with no break open is the
                        // traveller's own call.
                        "user_choice".to_string()
                    }),
                    fault,
                    break_id: None,
                    reverts_to: None,
                    moved: false,
                    actor: "owner",
                },
                fate,
            )
        };
        let outcome = journey_replace::replace(
            &app.database,
            &Replacement {
                journey_id,
                user_id: &user.id,
                from_leg_id: leg_id,
                through_leg_id,
                legs: &resolved,
                meta,
                trigger_fate: fate,
                now: now_utc(),
                idempotency: idempotency
                    .as_ref()
                    .map(|(key, hash)| (key.as_str(), hash.as_str())),
                freeze,
                regular: None,
                moved: None,
                reopen_break_id: None,
            },
        )
        .await
        .map_err(internal("replace legs"))?;
        if let (Replaced::Done { .. }, Some(state)) = (&outcome, missed_state) {
            metrics::counter!(
                ds_runtime::metrics::metric_name(MISSED_METRIC),
                "state" => state
            )
            .increment(1);
        }
        replaced_response(outcome)
    }
    .await;
    render(or_first_answer(&app, &user.id, idempotency.as_ref(), answer).await)
}

/// `GET /Journeys/{id}/revisions`'s body: every plan, newest first.
#[derive(Debug, Serialize, ts_rs::TS)]
pub(crate) struct RevisionsResponse {
    revisions: Vec<RevisionResponse>,
}

/// One plan as `GET /Journeys/{id}/revisions` serves it.
#[derive(Debug, Serialize, ts_rs::TS)]
#[serde(rename_all = "camelCase")]
pub(crate) struct RevisionResponse {
    #[serde(flatten)]
    revision: journey_revisions::Revision,
    /// Whether the plan can be gone back to ([`revert_allowed`]); never
    /// the current one.
    can_revert: bool,
}

/// `GET /Journeys/{id}/revisions`: every plan, newest first, each with its
/// legs, their fates (§7, §8.2 "Earlier plans") and what their trains did
/// (docs/journey-history.md). The owner's only: no group or share link reads it.
async fn get_revisions(
    State(app): State<App>,
    user: AuthenticatedUser,
    JourneyId(journey_id): JourneyId,
) -> Response {
    render(
        async {
            require_owner(&app, journey_id, &user.id).await?;
            let mut revisions = journey_revisions::list_revisions(&app.database, journey_id)
                .await
                .map_err(internal("list revisions"))?;
            let now = now_utc();
            // The plans are still worth serving without what their trains did.
            if let Err(err) =
                journey_train_records::attach(&app.database, journey_id, &mut revisions, now).await
            {
                tracing::warn!(error = ?err, journey_id, "could not read the journey's train records");
            }
            let latest = revisions.first();
            let can_revert: Vec<bool> = revisions
                .iter()
                .map(|revision| {
                    latest.is_some_and(|latest| {
                        latest.revision_no != revision.revision_no
                            && revert_allowed(revision, latest, now)
                    })
                })
                .collect();
            let revisions = revisions
                .into_iter()
                .zip(can_revert)
                .map(|(revision, can_revert)| RevisionResponse {
                    revision,
                    can_revert,
                })
                .collect();
            Ok(Json(RevisionsResponse { revisions }).into_response())
        }
        .await,
    )
}

/// Whether the plan `revision` can be gone back to (§14 Q12), `latest`
/// being the plan now:
///
/// - the one just replaced, within [`UNDO_WINDOW`] of the change;
/// - the one a "this train was missed" replacement (`user_missed`) just
///   replaced, until that replacement's first new train leaves, but at most
///   [`MISSED_UNDO_CAP`] after the change (DS-534): the traveller notices
///   they did not miss it later than 2 minutes on;
/// - any earlier one while its trains are all still to leave.
///
/// Never one with a leg to bring back that has no train or no times.
fn revert_allowed(
    revision: &journey_revisions::Revision,
    latest: &journey_revisions::Revision,
    now: DateTime<Utc>,
) -> bool {
    let current: Vec<Option<i64>> = latest.legs.iter().map(|leg| leg.source_leg_id).collect();
    let from = first_to_restore(&current, revision);
    if !revision.legs.iter().skip(from).all(restorable) {
        return false;
    }
    if latest.revision_no == revision.revision_no + 1 {
        if now - latest.created_at <= UNDO_WINDOW {
            return true;
        }
        if latest.cause.as_deref() == Some("user_missed")
            && missed_undo_until(revision, latest).is_some_and(|until| now <= until)
        {
            return true;
        }
    }
    revision.legs.iter().all(|leg| {
        leg.kind != journeys::LEG_KIND_TRAIN || leg.booked_departure.is_some_and(|d| d > now)
    })
}

/// Whether going back to a plan can make its leg `leg` again.
fn restorable(leg: &journey_revisions::RevisionLeg) -> bool {
    if leg.kind == journeys::LEG_KIND_TRAIN {
        leg.train_uid.is_some()
    } else {
        leg.planned_departure.is_some()
            && leg.planned_arrival.is_some()
            && leg.transit_mode.is_some()
    }
}

/// The index of the first leg that going back to `target` makes again: where
/// it differs from the journey's legs now (`current`, their ids); the legs
/// before it stay.
///
/// When that plan is this one with more legs after it (one deleted since,
/// say), the last leg is made again as that plan had it, followed by the rest,
/// as a replacement needs a leg to replace (review J4: this was a 409).
fn first_to_restore(current: &[Option<i64>], target: &journey_revisions::Revision) -> usize {
    let differs = current
        .iter()
        .zip(&target.legs)
        .position(|(id, old)| id.is_none() || old.source_leg_id != *id)
        .unwrap_or(current.len().min(target.legs.len()));
    if differs == current.len() && target.legs.len() > current.len() {
        differs.saturating_sub(1)
    } else {
        differs
    }
}

/// Whether two revisions' legs are the same ride: the same train on the
/// same date, or (untracked) the same times.
fn same_ride(a: &journey_revisions::RevisionLeg, b: &journey_revisions::RevisionLeg) -> bool {
    if a.kind == journeys::LEG_KIND_TRAIN && b.kind == journeys::LEG_KIND_TRAIN {
        a.train_uid == b.train_uid && a.service_date == b.service_date
    } else {
        a.kind == b.kind
            && a.planned_departure == b.planned_departure
            && a.planned_arrival == b.planned_arrival
    }
}

/// When the Undo of the `user_missed` revision `latest`, which replaced
/// `previous`, ends: the first departure of a leg it brought in (one
/// `previous` did not have), at most [`MISSED_UNDO_CAP`] after it was made.
/// `None` when no new leg's departure is known (the 2 minutes stand).
fn missed_undo_until(
    previous: &journey_revisions::Revision,
    latest: &journey_revisions::Revision,
) -> Option<DateTime<Utc>> {
    let first_departure = latest
        .legs
        .iter()
        .filter(|leg| !previous.legs.iter().any(|old| same_ride(old, leg)))
        .filter_map(|leg| leg.booked_departure.or(leg.planned_departure))
        .min()?;
    Some(first_departure.min(latest.created_at + MISSED_UNDO_CAP))
}

/// `POST /Journeys/{id}/revisions/{no}/revert` (optional
/// `Idempotency-Key`): back to plan `no` (the sheet's Undo), written as a
/// new revision. The legs from the first one that differs are replaced by
/// that plan's; a break the undone change accepted is open again. `409
/// revision_gone` once that plan no longer works (§14 Q12).
#[expect(
    clippy::too_many_lines,
    reason = "long but linear: find, check, rebuild the legs, replace, reopen"
)]
async fn post_revert(
    State(app): State<App>,
    user: AuthenticatedUser,
    JourneyId(journey_id): JourneyId,
    Path(RevisionParam { revision_no }): Path<RevisionParam>,
    headers: HeaderMap,
) -> Response {
    let idempotency = match idempotency(&headers, &("revert", journey_id, revision_no)) {
        Ok(idempotency) => idempotency,
        Err(err) => return render(Err(err)),
    };
    let answer = async {
        require_owner(&app, journey_id, &user.id).await?;
        if let Some(first) = first_answer(&app, &user.id, idempotency.as_ref()).await? {
            return Ok(first);
        }
        let now = now_utc();
        let revisions = journey_revisions::list_revisions(&app.database, journey_id)
            .await
            .map_err(internal("list revisions"))?;
        let latest = revisions.first().ok_or_else(not_found)?;
        let target = revisions
            .iter()
            .find(|r| r.revision_no == revision_no && r.revision_no != latest.revision_no)
            .ok_or_else(not_found)?;
        if !revert_allowed(target, latest, now) {
            return Err(RouteError::coded(
                StatusCode::CONFLICT,
                "revision_gone",
                "That plan no longer works.",
            ));
        }
        let current = journeys::list_legs_for_journey(&app.database, journey_id)
            .await
            .map_err(internal("list legs"))?;
        let ids: Vec<Option<i64>> = current.iter().map(|leg| Some(leg.id)).collect();
        let first_diff = first_to_restore(&ids, target);
        let (Some(from), Some(through)) = (current.get(first_diff), current.last()) else {
            return Err(RouteError::coded(
                StatusCode::CONFLICT,
                "revision_gone",
                "That plan no longer works.",
            ));
        };
        let mut legs = Vec::new();
        for old in &target.legs[first_diff.min(target.legs.len())..] {
            if old.kind == journeys::LEG_KIND_TRAIN {
                let Some(uid) = &old.train_uid else {
                    return Err(RouteError::coded(
                        StatusCode::CONFLICT,
                        "revision_gone",
                        "That plan has a leg with no train.",
                    ));
                };
                let trains_id =
                    crate::data::trains::find_or_create_train(&app.database, uid, old.service_date)
                        .await
                        .map_err(internal("find or create train"))?;
                legs.push(journeys::ItineraryLeg::Train {
                    trains_id,
                    service_date: old.service_date,
                    origin_crs: old.origin_crs.clone(),
                    destination_crs: old.destination_crs.clone(),
                    // A revision's booked times may be the api's own
                    // reading, not the calls picked, and it doesn't say.
                    booked: BookedCall::default(),
                });
            } else {
                let (Some(departure), Some(arrival), Some(mode)) = (
                    old.planned_departure,
                    old.planned_arrival,
                    &old.transit_mode,
                ) else {
                    // Refused, never left out: the plan gone back to
                    // would silently lose a leg (review J4).
                    return Err(RouteError::coded(
                        StatusCode::CONFLICT,
                        "revision_gone",
                        "That plan has a leg with no times.",
                    ));
                };
                // Its stops and network ride as that plan had them
                // (DS-237; a revision from before keeps none). The
                // timetable CHECK wants both stops with a network.
                let timetable = match (&old.transit_network, &old.transit_line_id) {
                    (Some(network), Some(line_id))
                        if old.origin_stop_id.is_some() && old.destination_stop_id.is_some() =>
                    {
                        Some(Box::new(journeys::LegTimetableFields {
                            network: network.clone(),
                            line_id: line_id.clone(),
                            headsign: old.headsign.clone(),
                            hint: None,
                        }))
                    }
                    _ => None,
                };
                legs.push(journeys::ItineraryLeg::Untracked(journeys::UntrackedLeg {
                    transit_mode: mode.clone(),
                    origin_place: old.origin_place.clone(),
                    destination_place: old.destination_place.clone(),
                    line_name: old.line_name.clone(),
                    planned_departure: departure,
                    planned_arrival: arrival,
                    origin_stop_id: old.origin_stop_id.clone(),
                    destination_stop_id: old.destination_stop_id.clone(),
                    timetable,
                }));
            }
        }
        let outcome = journey_replace::replace(
            &app.database,
            &Replacement {
                journey_id,
                user_id: &user.id,
                from_leg_id: from.id,
                through_leg_id: Some(through.id),
                legs: &legs,
                meta: RevisionMeta {
                    reason: Reason::Revert,
                    cause: Some("user_choice".to_string()),
                    fault: "none".to_string(),
                    break_id: None,
                    reverts_to: Some(revision_no),
                    moved: false,
                    actor: "owner",
                },
                trigger_fate: "not_used",
                now,
                idempotency: idempotency
                    .as_ref()
                    .map(|(key, hash)| (key.as_str(), hash.as_str())),
                freeze: Freeze::Arrived,
                regular: None,
                moved: None,
                reopen_break_id: latest.break_id,
            },
        )
        .await
        .map_err(internal("revert"))?;
        replaced_response(outcome)
    }
    .await;
    render(or_first_answer(&app, &user.id, idempotency.as_ref(), answer).await)
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct MutedBody {
    muted: bool,
}

/// `PUT /Journeys/{id}/suggestions-muted` `{muted}`: "Stop suggestions for
/// this journey" (§6.5). Pushes only; the banner still shows. 204.
async fn put_suggestions_muted(
    State(app): State<App>,
    user: AuthenticatedUser,
    JourneyId(journey_id): JourneyId,
    Json(body): Json<MutedBody>,
) -> Response {
    render(
        async {
            if journey_breaks::set_suggestions_muted(
                &app.database,
                journey_id,
                &user.id,
                body.muted,
            )
            .await
            .map_err(internal("mute suggestions"))?
            {
                Ok(StatusCode::NO_CONTENT.into_response())
            } else {
                Err(not_found())
            }
        }
        .await,
    )
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct OperatorFilterBody {
    operator_filter: Option<crate::data::journey_operator_filter::OperatorFilterRequest>,
}

/// `PUT /Journeys/{id}/operator-filter` `{operatorFilter: {mode, entries} |
/// null}` (2026-10-31): changes or clears the operator filter the journey's
/// replans honour (spec §6.9). 204; 400 for a filter `/Trips/plan` would
/// refuse (its codes checked against the journey's legs' dates); 404 for a
/// journey that isn't the caller's. Replans already stored are not redone.
async fn put_operator_filter(
    State(app): State<App>,
    user: AuthenticatedUser,
    JourneyId(journey_id): JourneyId,
    Json(body): Json<OperatorFilterBody>,
) -> Response {
    render(
        async {
            // Ownership first: the filter's codes are checked against the
            // journey's dates, so a 400 before the 404 told anyone whether
            // a journey id exists (review J9).
            require_owner(&app, journey_id, &user.id).await?;
            let filter = match &body.operator_filter {
                None => None,
                Some(request) => {
                    let filter = crate::data::journey_operator_filter::parse(request)
                        .map_err(|message| RouteError::from((StatusCode::BAD_REQUEST, message)))?;
                    let codes = filter.named_atoc_codes();
                    if !codes.is_empty() {
                        let dates: Vec<NaiveDate> = sqlx::query_scalar(
                            "SELECT DISTINCT service_date FROM journey_legs WHERE journey_id = $1",
                        )
                        .bind(journey_id)
                        .fetch_all(&app.database)
                        .await
                        .map_err(|err| internal("read the journey's dates")(err.into()))?;
                        let known = crate::data::reference::known_operator_codes(
                            &app.database,
                            &codes,
                            &dates,
                        )
                        .await
                        .map_err(internal("check operator codes"))?;
                        let unknown: Vec<&str> = codes
                            .iter()
                            .filter(|code| !known.contains(*code))
                            .map(String::as_str)
                            .collect();
                        if !unknown.is_empty() {
                            return Err(RouteError::from((
                                StatusCode::BAD_REQUEST,
                                format!(
                                    "operatorFilter: {} is not a known train operator code",
                                    unknown.join(", ")
                                ),
                            )));
                        }
                    }
                    Some(filter)
                }
            };
            if crate::data::journey_operator_filter::store(
                &app.database,
                journey_id,
                &user.id,
                filter.as_ref(),
            )
            .await
            .map_err(internal("store the operator filter"))?
            {
                Ok(StatusCode::NO_CONTENT.into_response())
            } else {
                Err(not_found())
            }
        }
        .await,
    )
}

/// Every alternative's response field, for the changelog's sake: the set
/// as served (`SuggestionSet`) and the replace answer
/// (`ReplaceResponse`) are the wire types.
#[cfg(test)]
mod wire_tests {
    use super::*;

    /// The floor follows the configured default and only a journey with
    /// more replaced train legs than that raises it.
    #[test]
    fn the_replan_cap_is_the_replaced_legs_with_the_configured_default_as_floor() {
        assert_eq!(replan_max_changes(1, 8), 8);
        assert_eq!(replan_max_changes(8, 8), 8);
        assert_eq!(replan_max_changes(11, 8), 11);
        assert_eq!(replan_max_changes(1, 4), 4);
        assert_eq!(replan_max_changes(6, 2), 6);
        assert_eq!(replan_max_changes(3, 12), 12);
    }

    #[test]
    fn the_alternatives_searches_ask_to_cross_midnight() {
        let query = across_midnight_query(
            "ZRC".to_string(),
            "ZRD".to_string(),
            "2099-05-05".parse().unwrap(),
            1650,
            "fastest",
            3,
            None,
        );
        assert!(query.across_midnight);
        assert_eq!(
            query.next_date_searched(),
            Some("2099-05-06".parse().unwrap())
        );
    }

    #[test]
    fn a_replace_answer_names_the_undo_revision() {
        let value = serde_json::to_value(journey_replace::ReplaceResponse {
            journey_id: 4,
            journey_public_id: "j_00000000000000000000000000000004".to_string(),
            revision_no: 3,
            new_leg_ids: vec![9],
            new_leg_public_ids: vec!["l_00000000000000000000000000000009".to_string()],
            undo_revision_no: Some(2),
            timetable_not_saved: None,
        })
        .unwrap();
        assert_eq!(
            value,
            serde_json::json!({
                "journeyId": 4, "journeyPublicId": "j_00000000000000000000000000000004",
                "revisionNo": 3, "newLegIds": [9],
                "newLegPublicIds": ["l_00000000000000000000000000000009"],
                "undoRevisionNo": 2
            })
        );
    }

    fn at(text: &str) -> DateTime<Utc> {
        text.parse().unwrap()
    }

    fn revision() -> journey_revisions::Revision {
        journey_revisions::Revision {
            id: 11,
            revision_no: 2,
            created_at: at("2026-09-17T09:10:00Z"),
            reason: "replace".to_string(),
            cause: Some("user_missed".to_string()),
            fault: Some("user".to_string()),
            break_id: Some(5),
            break_public_id: Some("b_00000000000000000000000000000005".to_string()),
            actor: "owner".to_string(),
            is_compensation_baseline: false,
            legs: vec![journey_revisions::RevisionLeg {
                position: 0,
                source_leg_id: Some(7),
                source_leg_public_id: Some("l_00000000000000000000000000000007".to_string()),
                kind: "untracked".to_string(),
                train_uid: None,
                service_date: NaiveDate::from_ymd_opt(2026, 9, 17).unwrap(),
                atoc_code: None,
                origin_crs: None,
                origin_name: None,
                destination_crs: None,
                destination_name: None,
                booked_departure: None,
                booked_arrival: None,
                transit_mode: Some("tube".to_string()),
                origin_place: Some("Euston".to_string()),
                destination_place: Some("Victoria".to_string()),
                line_name: Some("Victoria".to_string()),
                planned_departure: Some(at("2026-09-17T09:00:00Z")),
                planned_arrival: Some(at("2026-09-17T09:15:00Z")),
                ticket_ids: vec![3],
                fate: "missed".to_string(),
                origin_stop_id: Some("940GZZLUEUS".to_string()),
                destination_stop_id: None,
                transit_network: Some("tfl".to_string()),
                transit_line_id: Some("victoria".to_string()),
                headsign: None,
                depart_after: None,
                depart_before: None,
                arrive_after: None,
                arrive_before: None,
                record: None,
                trains_id: None,
                revision_id: 11,
            }],
        }
    }

    /// Within the two minutes too, a plan with a leg to bring back that had no
    /// train can't be gone back to; one whose leg without a train is still the
    /// journey's can.
    #[test]
    fn a_plan_with_a_leg_that_cannot_be_made_again_is_not_offered() {
        let leg = |id: i64, uid: Option<&str>| journey_revisions::RevisionLeg {
            source_leg_id: Some(id),
            kind: "train".to_string(),
            train_uid: uid.map(str::to_string),
            ..revision().legs[0].clone()
        };
        let plan =
            |no: i32, legs: Vec<journey_revisions::RevisionLeg>| journey_revisions::Revision {
                revision_no: no,
                legs,
                ..revision()
            };
        let now = revision().created_at + Duration::minutes(1);
        let latest = plan(2, vec![leg(1, None), leg(3, Some("B00001"))]);
        for (legs, allowed) in [
            (vec![leg(1, None), leg(2, Some("A00001"))], true),
            (vec![leg(1, None), leg(2, None)], false),
            (vec![leg(4, None), leg(2, Some("A00001"))], false),
            (
                vec![leg(1, None), leg(3, Some("B00001")), leg(5, None)],
                false,
            ),
        ] {
            assert_eq!(revert_allowed(&plan(1, legs), &latest, now), allowed);
        }
    }

    /// `GET .../revisions` was built with `json!` (each revision as
    /// serialized, plus `canRevert`); the typed body serves the same JSON.
    #[test]
    fn the_revisions_body_is_each_revision_and_whether_it_can_be_reverted() {
        let mut before = serde_json::to_value(revision()).unwrap();
        before["canRevert"] = serde_json::Value::Bool(true);
        let before = serde_json::json!({ "revisions": [before] });
        let after = serde_json::to_value(RevisionsResponse {
            revisions: vec![RevisionResponse {
                revision: revision(),
                can_revert: true,
            }],
        })
        .unwrap();
        assert_eq!(after, before);
        assert_eq!(after["revisions"][0]["canRevert"], true);
        assert_eq!(after["revisions"][0]["legs"][0]["fate"], "missed");
        assert!(after["revisions"][0].get("id").is_none());
        assert!(after["revisions"][0]["legs"][0].get("revisionId").is_none());
        // The tickets table's ids are not served (DS-534).
        assert!(after["revisions"][0]["legs"][0].get("ticketIds").is_none());
    }

    /// `409 suggestion_stale` was built with `json!`; the typed body
    /// serves the same JSON.
    #[test]
    fn a_stale_suggestion_answers_the_coded_error_and_the_fresh_break() {
        let now = at("2026-09-17T09:00:00Z");
        let row = BreakRow {
            id: 5,
            public_id: "b_00000000000000000000000000000005".to_string(),
            journey_id: 4,
            journey_public_id: "j_00000000000000000000000000000004".to_string(),
            user_id: "user-1".to_string(),
            detected_at: at("2026-09-17T08:55:00Z"),
            cause: "user_missed".to_string(),
            fault: "operator".to_string(),
            severity: 2,
            trigger_leg_id: Some(7),
            trigger_leg_public_id: Some("l_00000000000000000000000000000007".to_string()),
            trigger_trains_id: Some(70),
            break_position: 0,
            fingerprint: "f".to_string(),
            status: "open".to_string(),
            suggestions: None,
            suggestions_at: None,
            confirmations: 1,
            notified_at: None,
            notified_severity: None,
            opened_at: None,
            opened_via: Some("push".to_string()),
            resolved_at: None,
            accepted_revision_id: None,
        };
        let before = serde_json::json!({
            "error": "suggestion_stale",
            "message": "That train no longer works. Here are the latest options.",
            "break": BreakResponse::from_row(row.clone(), now),
        });
        let after = serde_json::to_value(SuggestionStaleResponse::new(row, now)).unwrap();
        assert_eq!(after, before);
        assert_eq!(
            after["break"]["faultNote"],
            "Your earlier train was late, so this counts as a missed connection."
        );
    }

    #[test]
    fn plan_cause_follows_an_open_break_on_the_leg() {
        assert_eq!(
            plan_cause(AskCause::Missed, None, 1),
            ("user_missed".to_string(), "user".to_string())
        );
        assert_eq!(
            plan_cause(AskCause::Choice, None, 1),
            ("user_choice".to_string(), "none".to_string())
        );
    }
}

#[cfg(test)]
mod db_tests;

#[cfg(test)]
mod live_ready_tests {
    use std::sync::Arc;

    use chrono::{DateTime, Duration, NaiveDate, Utc};
    use schedule_query::InterchangeData;

    use super::*;
    use crate::data::journey_feasibility::ConnectionRules;
    use crate::data::trip_plan_live;

    fn day() -> NaiveDate {
        NaiveDate::from_ymd_opt(2026, 11, 28).unwrap()
    }

    /// `hhmm` as a minute of the service day.
    fn at(hours: u32, minutes: u32) -> DateTime<Utc> {
        trip_plan_live::service_instant(day(), hours * 60 + minutes).unwrap()
    }

    fn train(
        uid: &str,
        board: (&str, &str),
        alight: &str,
        dep: [DateTime<Utc>; 2],
        arr: [DateTime<Utc>; 2],
    ) -> LegTiming {
        LegTiming::Train(TrainLegTiming {
            uid: uid.to_string(),
            date: day(),
            board_crs: board.0.to_string(),
            board_tiploc: board.1.to_string(),
            alight_crs: alight.to_string(),
            sched_dep: dep[0],
            live_dep: dep[1],
            sched_arr: arr[0],
            live_arr: arr[1],
            served: true,
            departed: false,
        })
    }

    fn untracked(from: DateTime<Utc>, minutes: i64) -> LegTiming {
        LegTiming::Untracked {
            departure: Some(from),
            arrival: Some(from + Duration::minutes(minutes)),
            rides: Vec::new(),
            walk: false,
        }
    }

    /// The owner's journey: a train into Euston 12:27, a 3 minute walk, a
    /// 17 minute Tube ride and a 2 minute walk (22 minutes, 12:49 at
    /// Vauxhall), then the 13:01 from Vauxhall (MSN 5, the default).
    /// `delay` is the first train's.
    fn journey(delay: i64) -> JourneyTimings {
        journey_with(delay, ConnectionRules::default())
    }

    /// [`journey`] judged with `rules`.
    fn journey_with(delay: i64, rules: ConnectionRules) -> JourneyTimings {
        let late = Duration::minutes(delay);
        let timings = vec![
            train(
                "L1",
                ("MAN", "MNCRPIC"),
                "EUS",
                [at(10, 0), at(10, 0)],
                [at(12, 27), at(12, 27) + late],
            ),
            untracked(at(12, 27), 3),
            untracked(at(12, 30), 17),
            untracked(at(12, 47), 2),
            train(
                "L5",
                ("VXH", "VAUXHLM"),
                "WAT",
                [at(13, 1), at(13, 1)],
                [at(13, 30), at(13, 30)],
            ),
        ];
        JourneyTimings::from_timings(timings, Arc::new(InterchangeData::default()), rules)
    }

    /// The owner's rules with 5 extra change minutes (DS-757).
    fn five_extra() -> ConnectionRules {
        ConnectionRules {
            tight: true,
            extra_change_minutes: 5,
        }
    }

    #[test]
    fn depart_after_is_the_shifted_ready_time_plus_the_change_time() {
        // 7 late: ready at Vauxhall 12:56, plus the MSN 5.
        assert_eq!(live_ready_for(&journey(7), 4), Some(at(13, 1)));
        // 8 late: 12:57 + 5; the planned arrival (12:49 + 5) is no longer
        // what the traveller can make.
        assert_eq!(live_ready_for(&journey(8), 4), Some(at(13, 2)));
        assert_eq!(live_ready_for(&journey(0), 4), Some(at(12, 54)));
    }

    #[test]
    fn a_train_the_connection_rule_calls_missed_is_not_offered() {
        // 9 late: ready 12:58, plus 5 = 13:03. A 12:57 or 13:01 train is
        // gone for the traveller.
        let ready = live_ready_for(&journey(9), 4).unwrap();
        for departure in [at(12, 57), at(13, 1)] {
            assert!(departure < ready);
        }
    }

    #[test]
    fn the_original_train_is_offered_only_while_it_can_be_caught() {
        let now = at(12, 40);
        let original = |delay: i64| {
            let timings = journey(delay);
            let ready = live_ready_for(&timings, 4);
            let LegTiming::Train(timing) = &timings.timings[4] else {
                unreachable!()
            };
            original_catchable(Some(timing), false, ready, now)
        };
        // Ready 13:01 for the 13:01 train: equal is enough, as the rule.
        assert!(original(7));
        assert!(!original(8));
        assert!(original(0));
        // Cancelled or gone: never.
        let timings = journey(0);
        let LegTiming::Train(timing) = &timings.timings[4] else {
            unreachable!()
        };
        assert!(!original_catchable(Some(timing), true, None, now));
        assert!(!original_catchable(Some(timing), false, None, at(13, 2)));
        let mut unserved = timing.clone();
        unserved.served = false;
        assert!(!original_catchable(Some(&unserved), false, None, now));
    }

    /// More delay never makes an earlier train catchable: the ready time
    /// never falls, so the trains that clear it only ever shrink.
    #[test]
    fn more_delay_never_makes_an_earlier_alternative_appear() {
        let departures: Vec<DateTime<Utc>> =
            (50..70).map(|m| at(12, 0) + Duration::minutes(m)).collect();
        let mut previous: Option<(DateTime<Utc>, Vec<DateTime<Utc>>)> = None;
        for delay in 0..=30 {
            let ready = live_ready_for(&journey(delay), 4).unwrap();
            let offered: Vec<DateTime<Utc>> =
                departures.iter().copied().filter(|d| *d >= ready).collect();
            if let Some((was_ready, was)) = &previous {
                assert!(ready >= *was_ready, "ready fell at delay {delay}");
                assert!(
                    offered.iter().all(|d| was.contains(d)),
                    "a train appeared at delay {delay}"
                );
            }
            previous = Some((ready, offered));
        }
    }

    #[test]
    fn the_owners_extra_change_minutes_move_the_ready_time() {
        // 7 late: ready at Vauxhall 12:56, the MSN 5 and the extra 5.
        let timings = journey_with(7, five_extra());
        assert_eq!(live_ready_for(&timings, 4), Some(at(13, 6)));
        // The same without the buffer: as it was.
        assert_eq!(ready_for_with(&timings, 4, false), Some(at(13, 1)));
        // Tight rules off: the extra is not applied, wherever it came from.
        let off = journey_with(7, ConnectionRules::default().with_extra(5));
        assert_eq!(live_ready_for(&off, 4), Some(at(13, 1)));
    }

    #[test]
    fn the_five_minute_fallback_carries_the_extra() {
        // Leg 3 is a walk, not a train: no change time to work out.
        assert_eq!(live_ready_for(&journey(0), 3), Some(at(12, 52)));
        let timings = journey_with(0, five_extra());
        assert_eq!(live_ready_for(&timings, 3), Some(at(12, 57)));
        assert_eq!(ready_for_with(&timings, 3, false), Some(at(12, 52)));
    }

    /// The original train is judged on the time without the buffer, the
    /// alternatives on the buffered one.
    #[test]
    fn the_original_is_judged_without_the_buffer_and_alternatives_with_it() {
        let now = at(12, 40);
        let timings = journey_with(7, five_extra());
        let LegTiming::Train(timing) = &timings.timings[4] else {
            unreachable!()
        };
        // 13:01 for the traveller ready from 13:01 without the buffer: a
        // tight change is still the plan.
        let unbuffered = ready_for_with(&timings, 4, false);
        let buffered = live_ready_for(&timings, 4);
        assert!(original_catchable(Some(timing), false, unbuffered, now));
        assert!(!original_catchable(Some(timing), false, buffered, now));
        // Another train at 13:03 is not offered: it needs the buffered 13:06.
        let offered = |departure| departure >= buffered.unwrap();
        assert!(!offered(at(13, 3)));
        assert!(offered(at(13, 6)));
        // Past the unbuffered time the original is gone too.
        let late = journey_with(8, five_extra());
        let LegTiming::Train(timing) = &late.timings[4] else {
            unreachable!()
        };
        assert!(!original_catchable(
            Some(timing),
            false,
            ready_for_with(&late, 4, false),
            now
        ));
    }
}
