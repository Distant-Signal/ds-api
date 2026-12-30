//! The regular journeys plan sweep (distant-signal's
//! docs/superpowers/specs/2026-11-06-regular-journeys-design.md §6.2): the
//! planner chooses the day's train for each occurrence of a regular journey
//! with a target. Every `REGULAR_PLAN_SWEEP_INTERVAL_SECS`, under its own
//! advisory lock (`ds_runtime::advisory_locks::REGULAR_PLAN_SWEEP`, so with
//! several api replicas one runs it), at most
//! `REGULAR_PLAN_SWEEP_MAX_OCCURRENCES_PER_TICK` occurrences, the api takes
//! each occurrence dated London's today or tomorrow whose template has a
//! target and that
//!
//! - hasn't started, has never had a break and has only its booked plan
//!   (`journey_revisions::still_planning`'s rule), and its target is still to
//!   come. Any other day is only looked at when a train the sweep committed is
//!   withdrawn (6), and never once its owner replaced one of those trains;
//! - has no train its owner picked (a `manual` train leg), and wasn't moved
//!   or replaced by them, to a way with a train or without: the owner's
//!   choice (`regular_plan::owner_picked_sql`) is never replaced, nor
//!   suggested over;
//! - is due: never planned, planned against an older schedule publish
//!   (`regular_plan_marker`), or the morning check (the first tick after
//!   `REGULAR_PLAN_SWEEP_MORNING_CHECK_HOUR`, 05:00, London time on the
//!   service date, when it was planned before then).
//!
//! The legs the owner added to the day stay where they are, and those they
//! deleted stay out (`regular_plan::OwnerEdits`): only the itineraries that go
//! with what is left count (`PlanOption::fit`), and in auto mode those whose
//! trains the added legs reach come first.
//!
//! For each it
//!
//! 1. leaves a day with no published timetable (and a target already past,
//!    or in the missing hour of a clock change) `pending`: "no service" is
//!    never decided on a day the timetable doesn't cover;
//! 2. plans the target (on a weekday with a different time, R3's
//!    `data::day_overrides`, that day's target, and later that day's usual
//!    train) through its own planning slot (`ReplanSlot::Regular`,
//!    one permit, never a user's or the break sweep's), with the template's
//!    vias, avoids, `maxChanges` ([`change_limit`]) and operator filter, with
//!    live data, so a train known to be cancelled is never picked;
//! 3. chooses (`regular_plan::choose`): the usual trains, else the usual
//!    operator within 5 minutes, else the target's best;
//! 4. in remind mode stores the choice and up to four alternatives
//!    (`suggested`) and commits nothing; in auto mode commits the choice
//!    over every leg with `journey_replace::replace` (`committed`; the
//!    journey is still being planned, so revision 1, the booked plan, is
//!    refreshed). A committed day is replaced again only when one of its
//!    trains no longer runs that day in the timetable (an STP cancellation
//!    or a CIF change caught by the morning check or a new publish); a
//!    train late or cancelled in live data is a break's concern (phase 4),
//!    never this sweep's;
//! 5. with no itinerary on a published day, or none that goes with the
//!    owner's edits, stores `no_service` (the notifier's "needs attention" push
//!    reads it), and on a day the owner didn't edit whether the timetable has
//!    no train at all ([`no_trains`]);
//! 6. takes a train that no longer runs off a leg the sweep committed when
//!    there is nothing to put in its place ([`give_up`]), so that the push has a
//!    leg to be about.
//!
//! The api never pushes. Off unless `REGULAR_PLAN_SWEEP_ENABLED` (the
//! chart's `api.regularJourneys.planSweep.enabled`, default false).

use std::time::{Duration as StdDuration, Instant};

use chrono::{DateTime, Duration, NaiveDate, NaiveTime, Timelike, Utc};
use sqlx::types::Json;

use crate::app::App;
use crate::data::journey_breaks;
use crate::data::journey_repeat::NIGHT_ENDS_MINUTE;
use crate::data::journey_replace::{self, Freeze, RegularWrite, Replaced, Replacement};
use crate::data::journey_revisions::{self, Reason, RevisionMeta};
use crate::data::journey_templates;
use crate::data::journeys;
use crate::data::regular_journeys::{self, PlanOptions, UsualItinerary};
use crate::data::regular_plan::{self, LooseTickets, NoTrains, OwnerEdits, PlanOption, StoredPlan};
use crate::data::trip_planning_itinerary::{MAX_CHANGES_LIMIT, PlannedItinerary, TimeBound};
use crate::routes::trips::{ReplanQuery, ReplanSlot};

/// The sweep's tunables, from the environment (chart
/// `api.regularJourneys.planSweep`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SweepConfig {
    /// `REGULAR_PLAN_SWEEP_ENABLED` (default false).
    pub enabled: bool,
    /// `REGULAR_PLAN_SWEEP_INTERVAL_SECS` (300).
    pub interval_secs: u64,
    /// `REGULAR_PLAN_SWEEP_MAX_OCCURRENCES_PER_TICK` (200).
    pub max_occurrences_per_tick: i64,
    /// `REGULAR_PLAN_SWEEP_MORNING_CHECK_HOUR` (5): London's hour of the
    /// morning check, 0 to 23.
    pub morning_check_hour: u32,
}

impl Default for SweepConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            interval_secs: 300,
            max_occurrences_per_tick: 200,
            morning_check_hour: 5,
        }
    }
}

impl SweepConfig {
    pub fn from_env() -> Self {
        use crate::data::trip_plan_live::{env_bool, env_num};
        let default = Self::default();
        Self {
            enabled: env_bool("REGULAR_PLAN_SWEEP_ENABLED", default.enabled),
            interval_secs: env_num("REGULAR_PLAN_SWEEP_INTERVAL_SECS", default.interval_secs)
                .max(1),
            max_occurrences_per_tick: env_num(
                "REGULAR_PLAN_SWEEP_MAX_OCCURRENCES_PER_TICK",
                default.max_occurrences_per_tick,
            )
            .max(1),
            morning_check_hour: env_num(
                "REGULAR_PLAN_SWEEP_MORNING_CHECK_HOUR",
                default.morning_check_hour,
            )
            .min(23),
        }
    }
}

/// The sweep as a `ds_store::loops` loop, under its advisory lock.
pub fn loop_spec(app: App, config: &SweepConfig) -> ds_store::loops::LoopSpec {
    let config = config.clone();
    ds_store::loops::LoopSpec::new(
        ds_runtime::advisory_locks::REGULAR_PLAN_SWEEP,
        StdDuration::from_secs(config.interval_secs),
        move |_pool| {
            let app = app.clone();
            let config = config.clone();
            async move {
                let started = Instant::now();
                let result = run_sweep(&app, &config, Utc::now()).await;
                metrics::histogram!(ds_runtime::metrics::metric_name(
                    "api_regular_plan_sweep_seconds"
                ))
                .record(started.elapsed().as_secs_f64());
                match result {
                    Ok(swept) => {
                        if swept.occurrences > 0 {
                            tracing::info!(?swept, "regular plan sweep");
                        }
                        Ok(())
                    }
                    Err(err) => {
                        tracing::error!(error = ?err, "regular plan sweep failed; will retry next interval");
                        Err(err)
                    }
                }
            }
        },
    )
}

/// What one tick did.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Swept {
    pub occurrences: usize,
    pub suggested: usize,
    pub committed: usize,
    pub kept: usize,
    pub no_service: usize,
    pub pending: usize,
    pub skipped: usize,
}

/// What the sweep did with one occurrence.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Outcome {
    /// Remind mode: the choice and alternatives stored.
    Suggested,
    /// Auto mode: the choice committed over the legs.
    Committed,
    /// Auto mode, already committed and every train still runs: the plan
    /// and marker refreshed, the legs left alone.
    Kept,
    /// No itinerary on a published day.
    NoService,
    /// Nothing decided: no timetable for the day, a target already past,
    /// or options the sweep can't plan.
    Pending,
    /// The journey changed under the sweep (a pick, a break, a start):
    /// nothing written.
    Skipped,
}

impl Outcome {
    fn label(self) -> &'static str {
        match self {
            Outcome::Suggested => "suggested",
            Outcome::Committed => "committed",
            Outcome::Kept => "kept",
            Outcome::NoService => "no_service",
            Outcome::Pending => "pending",
            Outcome::Skipped => "skipped",
        }
    }
}

/// One due occurrence, as the candidate query reads it.
#[derive(Debug, sqlx::FromRow)]
struct Candidate {
    journey_id: i64,
    user_id: String,
    service_date: NaiveDate,
    default_match_mode: String,
    origin_crs: String,
    destination_crs: String,
    target_kind: String,
    target_time: NaiveTime,
    target_day_offset: i16,
    plan_options: Option<Json<serde_json::Value>>,
    usual_itinerary: Option<Json<serde_json::Value>>,
    /// The template's own, also on a weekday with a different time.
    template_itinerary: Option<Json<serde_json::Value>>,
    regular_plan_status: Option<String>,
    regular_planned_at: Option<DateTime<Utc>>,
    /// It is no longer the sweep's to plan (a break, a later revision, a target
    /// that has passed): only a withdrawn train is dealt with.
    only_withdrawn: bool,
    /// One of its trains no longer runs.
    has_withdrawn: bool,
}

/// SQL: whether the journey `j` has had a break or a revision after the booked
/// plan.
const PLAN_CHANGED_SQL: &str = "\
(EXISTS (SELECT 1 FROM journey_breaks b WHERE b.journey_id = j.id) \
  OR EXISTS (SELECT 1 FROM journey_revisions r \
              WHERE r.journey_id = j.id AND r.revision_no > 1))";

/// The candidates: due occurrences of target templates dated today or
/// tomorrow (London), oldest service date first. On a weekday with a
/// different time (R3, `data::day_overrides`) the target and usual
/// itinerary are that day's; the stations and plan options are the
/// template's. The date is that of the day's own legs, so a day left with none
/// is its owner's. `$1` now, `$2` London's
/// today, `$3` the schedule marker, `$4` the morning check hour, `$5` the
/// limit.
fn candidates_sql() -> String {
    let started = regular_journeys::occurrence_started_sql("j", "$1", "$2");
    let picked = regular_plan::owner_picked_sql("j.id");
    let added = regular_plan::owner_added_sql("j", "l.id");
    let withdrawn = format!(
        "EXISTS (SELECT 1 FROM journey_legs w WHERE w.journey_id = j.id AND {})",
        regular_plan::withdrawn_leg_sql("j", "w")
    );
    let kept = regular_plan::sweep_trains_kept_sql("j");
    let settled = format!(
        "({PLAN_CHANGED_SQL} \
          OR (COALESCE(j.regular_plan_status, 'pending') <> 'pending' \
              AND (d.service_date \
                   + COALESCE(o.target_day_offset, jt.target_day_offset)::int \
                   + COALESCE(o.target_time, jt.target_time)) AT TIME ZONE 'Europe/London' \
                  <= $1))"
    );
    format!(
        "SELECT j.id AS journey_id, j.user_id, d.service_date, jt.default_match_mode, \
                jt.origin_crs, jt.destination_crs, \
                COALESCE(o.target_kind, jt.target_kind) AS target_kind, \
                COALESCE(o.target_time, jt.target_time) AS target_time, \
                COALESCE(o.target_day_offset, jt.target_day_offset) AS target_day_offset, \
                jt.plan_options, \
                CASE WHEN o.template_id IS NOT NULL THEN o.usual_itinerary \
                     ELSE jt.usual_itinerary END AS usual_itinerary, \
                jt.usual_itinerary AS template_itinerary, \
                j.regular_plan_status, j.regular_planned_at, \
                {settled} AS only_withdrawn, {withdrawn} AS has_withdrawn \
         FROM journey_templates jt \
         JOIN journeys j ON j.source_template_id = jt.id AND j.user_id = jt.user_id \
         CROSS JOIN LATERAL (SELECT MIN(l.service_date) AS service_date \
                             FROM journey_legs l WHERE l.journey_id = j.id \
                               AND NOT {added}) d \
         LEFT JOIN journey_template_day_overrides o \
                ON o.template_id = jt.id \
               AND o.weekday = EXTRACT(ISODOW FROM d.service_date)::smallint \
         WHERE jt.target_kind IS NOT NULL \
           AND d.service_date BETWEEN $2 AND $2 + 1 \
           AND (NOT {settled} \
                OR ((j.regular_plan_status = 'committed' \
                     OR (j.regular_plan_status = 'no_service' \
                         AND COALESCE(j.regular_plan -> 'sweepLegIds', '[]') <> '[]')) \
                    AND {kept} \
                    AND {withdrawn} \
                    AND EXISTS (SELECT 1 FROM schedule_destination_departures p \
                                 WHERE p.service_date = d.service_date))) \
           AND NOT {picked} \
           AND NOT {started} \
           AND (j.regular_plan_status IS NULL \
                OR j.regular_plan_marker IS DISTINCT FROM $3 \
                OR (d.service_date = $2 \
                    AND $1 >= (d.service_date + make_time($4, 0, 0)) AT TIME ZONE 'Europe/London' \
                    AND j.regular_planned_at < \
                        (d.service_date + make_time($4, 0, 0)) AT TIME ZONE 'Europe/London')) \
         ORDER BY d.service_date, j.id LIMIT $5"
    )
}

/// One tick (see the module doc), as of `now`. An occurrence that fails is
/// logged and skipped; the tick goes on.
pub async fn run_sweep(
    app: &App,
    config: &SweepConfig,
    now: DateTime<Utc>,
) -> anyhow::Result<Swept> {
    let today = regular_journeys::london_date(now);
    let marker = crate::routes::trips::schedule_marker(&app.database).await?;
    let candidates: Vec<Candidate> = sqlx::query_as(&candidates_sql())
        .bind(now)
        .bind(today)
        .bind(&marker)
        .bind(i32::try_from(config.morning_check_hour).unwrap_or(5))
        .bind(config.max_occurrences_per_tick)
        .fetch_all(&app.database)
        .await?;
    let mut swept = Swept::default();
    for candidate in candidates {
        swept.occurrences += 1;
        let journey_id = candidate.journey_id;
        let outcome = match plan_occurrence(app, &candidate, &marker, now).await {
            Ok(outcome) => outcome,
            Err(err) => {
                tracing::warn!(error = ?err, journey_id, "regular plan sweep: one occurrence failed");
                metrics::counter!(
                    ds_runtime::metrics::metric_name("api_regular_plan_total"),
                    "result" => "error"
                )
                .increment(1);
                continue;
            }
        };
        metrics::counter!(
            ds_runtime::metrics::metric_name("api_regular_plan_total"),
            "result" => outcome.label()
        )
        .increment(1);
        match outcome {
            Outcome::Suggested => swept.suggested += 1,
            Outcome::Committed => swept.committed += 1,
            Outcome::Kept => swept.kept += 1,
            Outcome::NoService => swept.no_service += 1,
            Outcome::Pending => swept.pending += 1,
            Outcome::Skipped => swept.skipped += 1,
        }
    }
    Ok(swept)
}

/// The target as an instant, `None` in the missing hour of a spring clock
/// change (that day's target is skipped, as the notifier's stage 2 does).
fn target_instant(date: NaiveDate, time: NaiveTime, day_offset: i16) -> Option<DateTime<Utc>> {
    let day = date + Duration::days(i64::from(day_offset));
    common::zone::london_to_utc_earliest(day.and_time(time))
}

/// A transaction with the journey locked. In a statement of its own: an update
/// that waited for a move would check the owner's choice as it was before.
async fn lock_journey(
    app: &App,
    journey_id: i64,
) -> anyhow::Result<sqlx::Transaction<'static, sqlx::Postgres>> {
    let mut tx = app.database.begin().await?;
    sqlx::query("SELECT id FROM journeys WHERE id = $1 FOR UPDATE")
        .bind(journey_id)
        .execute(&mut *tx)
        .await?;
    Ok(tx)
}

/// Records `pending` (with the marker, so the occurrence waits for the next
/// publish or the morning check rather than every tick) unless the
/// occurrence already has a plan, which is then left as it is, but for the
/// reason of a `no_service` day ([`no_trains`]): there are trains after all, or
/// it can't be told.
async fn mark_pending(
    app: &App,
    candidate: &Candidate,
    marker: &str,
    now: DateTime<Utc>,
) -> anyhow::Result<Outcome> {
    let mut tx = lock_journey(app, candidate.journey_id).await?;
    sqlx::query(&format!(
        "UPDATE journeys SET regular_plan_status = 'pending', regular_plan_marker = $2, \
                regular_planned_at = $3 \
         WHERE id = $1 AND (regular_plan_status IS NULL OR regular_plan_status = 'pending') \
           AND NOT {}",
        regular_plan::owner_picked_sql("$1")
    ))
    .bind(candidate.journey_id)
    .bind(marker)
    .bind(now)
    .execute(&mut *tx)
    .await?;
    sqlx::query(
        "UPDATE journeys SET regular_plan = regular_plan || '{\"noTrains\": null}' \
         WHERE id = $1 AND regular_plan_status = 'no_service' \
           AND regular_plan ->> 'noTrains' IS NOT NULL",
    )
    .bind(candidate.journey_id)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(Outcome::Pending)
}

/// Writes a plan that commits nothing, if the occurrence's plan and the
/// owner's edits are still those read (`regular_planned_at`, `edits`).
/// `Skipped` when they aren't.
#[expect(
    clippy::too_many_arguments,
    reason = "what is written and what it is written over, each its own"
)]
async fn store(
    app: &App,
    candidate: &Candidate,
    edits: &OwnerEdits,
    plan: &StoredPlan,
    status: &str,
    marker: &str,
    now: DateTime<Utc>,
    outcome: Outcome,
) -> anyhow::Result<Outcome> {
    let mut tx = lock_journey(app, candidate.journey_id).await?;
    if regular_plan::read_edits(&mut *tx, candidate.journey_id).await? != *edits {
        tx.rollback().await?;
        return Ok(Outcome::Skipped);
    }
    let written = sqlx::query(&format!(
        "UPDATE journeys SET regular_plan = {}, regular_plan_status = $3, \
                regular_plan_marker = $4, regular_planned_at = $5 \
         WHERE id = $1 AND regular_planned_at IS NOT DISTINCT FROM $6 \
           AND NOT {}",
        regular_plan::PLAN_WITH_EDITS_SQL,
        regular_plan::owner_picked_sql("$1")
    ))
    .bind(candidate.journey_id)
    .bind(Json(plan))
    .bind(status)
    .bind(marker)
    .bind(now)
    .bind(candidate.regular_planned_at)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(if written.rows_affected() == 1 {
        outcome
    } else {
        Outcome::Skipped
    })
}

/// Stores a new `plan` for a committed day whose legs stay as they are.
async fn keep(
    app: &App,
    candidate: &Candidate,
    edits: &OwnerEdits,
    plan: StoredPlan,
    marker: &str,
    now: DateTime<Utc>,
) -> anyhow::Result<Outcome> {
    let (stored, ..) = regular_plan::read_stored(&app.database, candidate.journey_id).await?;
    let kept = StoredPlan {
        sweep_leg_ids: stored.map(|s| s.sweep_leg_ids).unwrap_or_default(),
        ..plan
    };
    store(
        app,
        candidate,
        edits,
        &kept,
        "committed",
        marker,
        now,
        Outcome::Kept,
    )
    .await
}

/// A train of the day's that no longer runs, for [`give_up`].
#[derive(Debug, sqlx::FromRow)]
struct WithdrawnLeg {
    id: i64,
    train_subscription_id: i64,
    trains_id: i64,
    departure: Option<DateTime<Utc>>,
}

/// Takes the train off each leg whose train no longer runs, for the leg to be
/// matched again around the time it left: the notifier's "needs attention" push
/// is about a leg with no train. An open break was about a plan that is gone,
/// so it ends, unless it is about a cancelled train still on its leg. All the
/// day's tickets left without a train, `None` when every train runs. The caller holds the account and the journey; the
/// trains come before the legs.
async fn unmatch_withdrawn(
    tx: &mut sqlx::PgConnection,
    candidate: &Candidate,
    now: DateTime<Utc>,
) -> anyhow::Result<Option<Vec<LooseTickets>>> {
    let journey_id = candidate.journey_id;
    let withdrawn: Vec<WithdrawnLeg> = sqlx::query_as(&format!(
        "SELECT l.id, l.train_subscription_id, ts.trains_id, \
                COALESCE(l.booked_departure, ts.pin_scheduled_departure) AS departure \
         FROM journeys j JOIN journey_legs l ON l.journey_id = j.id \
         JOIN train_subscriptions ts ON ts.id = l.train_subscription_id \
         WHERE j.id = $1 AND {} ORDER BY ts.trains_id",
        regular_plan::withdrawn_leg_sql("j", "l")
    ))
    .bind(journey_id)
    .fetch_all(&mut *tx)
    .await?;
    if withdrawn.is_empty() {
        return Ok(None);
    }
    // With those still waiting from a train withdrawn before.
    let (_, mut loose) = regular_plan::loose_tickets_of(&mut *tx, journey_id, &[]).await?;
    journey_revisions::ensure_booked(&mut *tx, journey_id).await?;
    let planning = journey_revisions::still_planning(&mut *tx, journey_id, now).await?;
    for leg in &withdrawn {
        ds_runtime::pg::lock_user_train_subscription(&mut *tx, &candidate.user_id, leg.trains_id)
            .await?;
    }
    for leg in &withdrawn {
        let (after, before, arrive_before) = match leg.departure {
            Some(departure) => {
                let departs = common::zone::london_local(departure).time();
                let (after, before) = journey_templates::window_around_departure(departs);
                (Some(after), Some(before), None)
            }
            None if candidate.target_kind == "arrive_by" => {
                (None, None, Some(candidate.target_time))
            }
            None => (Some(candidate.target_time), None, None),
        };
        sqlx::query(
            "UPDATE journey_legs l \
             SET match_mode = 'unmatched', train_subscription_id = NULL, \
                 origin_crs = COALESCE(l.origin_crs, ts.pin_origin_crs), \
                 destination_crs = COALESCE(l.destination_crs, ts.pin_destination_crs), \
                 booked_departure = NULL, booked_arrival = NULL, \
                 depart_after = $2, depart_before = $3, arrive_after = NULL, \
                 arrive_before = $4, window_searched = TRUE \
             FROM train_subscriptions ts \
             WHERE l.id = $1 AND ts.id = l.train_subscription_id",
        )
        .bind(leg.id)
        .bind(after)
        .bind(before)
        .bind(arrive_before)
        .execute(&mut *tx)
        .await?;
        let tickets =
            LooseTickets::of_leg(&mut *tx, journey_id, leg.id, leg.train_subscription_id).await?;
        journeys::release_leg_subscription(
            &mut *tx,
            &candidate.user_id,
            leg.train_subscription_id,
            None,
            true,
        )
        .await?;
        loose.extend(tickets);
    }
    // After a break the booked plan stays as it was; the change isn't the
    // owner's, for a revision to say so.
    if planning {
        journey_revisions::record_plan_change(&mut *tx, journey_id, now).await?;
    }
    let open: Option<i64> = sqlx::query_scalar(
        "SELECT b.id FROM journey_breaks b WHERE b.journey_id = $1 AND b.status = 'open' \
            AND NOT (b.cause = 'cancelled' AND EXISTS ( \
                SELECT 1 FROM journey_legs l \
                 WHERE l.id = b.trigger_leg_id AND l.train_subscription_id IS NOT NULL))",
    )
    .bind(journey_id)
    .fetch_optional(&mut *tx)
    .await?;
    if let Some(open) = open {
        journey_breaks::resolve(&mut *tx, open, "recovered", None, None).await?;
    }
    Ok(Some(loose))
}

/// Whether a day's own timetable has every train for the target. One on the
/// next day is also for that date's trains, and one in the small hours for the
/// last of the night before; neither is searched.
fn day_has_all_trains(target_time: NaiveTime, day_offset: i16) -> bool {
    day_offset == 0 && target_time.hour() * 60 + target_time.minute() >= NIGHT_ENDS_MINUTE
}

/// What `query` finds in the timetable alone, within its limit on changes.
/// `None` when its date has none.
async fn timetabled(
    app: &App,
    query: ReplanQuery,
) -> anyhow::Result<Option<Vec<PlannedItinerary>>> {
    let mut query = ReplanQuery {
        live: false,
        ..query
    };
    crate::routes::regular_plan::best_ways(app, &mut query, ReplanSlot::Regular)
        .await
        .map_err(|(status, message)| anyhow::anyhow!("plan failed ({status}): {message}"))
}

/// The reason for a day whose search, `query`, found nothing: that the
/// timetable has no train. `None` when it has, and they are all cancelled, or
/// when another date's may do: [`day_has_all_trains`], or one that left the night
/// before and still runs in the morning.
///
/// A way that needs last night's sleeper and then one of today's trains isn't
/// found by either search.
async fn no_trains(
    app: &App,
    candidate: &Candidate,
    query: &ReplanQuery,
) -> anyhow::Result<Option<NoTrains>> {
    if !day_has_all_trains(candidate.target_time, candidate.target_day_offset) {
        return Ok(None);
    }
    // Without live data the first search was the timetable's answer.
    if crate::routes::trips::runs_now(query.date)
        && timetabled(app, query.clone())
            .await?
            .is_none_or(|found| !found.is_empty())
    {
        return Ok(None);
    }
    let Some(before) = query.date.pred_opt() else {
        return Ok(None);
    };
    // `query`'s own date is done.
    let overnight = ReplanQuery {
        across_midnight: false,
        ..query.clone().starting_the_day_before(before)
    };
    if timetabled(app, overnight)
        .await?
        .is_none_or(|found| found.iter().any(|way| way.departure_min >= 1440))
    {
        return Ok(None);
    }
    Ok(Some(NoTrains {
        origin_crs: candidate.origin_crs.clone(),
        destination_crs: candidate.destination_crs.clone(),
        target_kind: candidate.target_kind.clone(),
        target_time: candidate.target_time,
        limited: query.limited(),
    }))
}

/// The most changes a plan may have, `None` without a limit. A usual itinerary
/// with more raises it: its owner chose that way with the limit set, as a
/// `/Trips/plan` search for the fastest only warns of it.
fn change_limit(
    options: &PlanOptions,
    usual: Option<&UsualItinerary>,
    template: Option<&UsualItinerary>,
) -> Option<u32> {
    let limit = u32::try_from(options.max_changes?).ok()?;
    let usual = usual.into_iter().chain(template);
    Some(
        usual
            .map(UsualItinerary::change_count)
            .fold(limit, u32::max)
            .min(MAX_CHANGES_LIMIT),
    )
}

/// There is no way to plan the day: `no_service`, and a train that no longer
/// runs comes off it ([`unmatch_withdrawn`]). `no_trains` when that is why.
async fn give_up(
    app: &App,
    candidate: &Candidate,
    edits: &OwnerEdits,
    no_trains: Option<NoTrains>,
    marker: &str,
    now: DateTime<Utc>,
) -> anyhow::Result<Outcome> {
    let journey_id = candidate.journey_id;
    let mut tx = app.database.begin().await?;
    // Before the journey, as account deletion takes them.
    let mut as_read = crate::data::account::hold_account(&mut tx, &candidate.user_id).await?;
    if as_read {
        sqlx::query("SELECT id FROM journeys WHERE id = $1 FOR UPDATE")
            .bind(journey_id)
            .execute(&mut *tx)
            .await?;
        as_read = sqlx::query_scalar(&format!(
            "SELECT j.regular_planned_at IS NOT DISTINCT FROM $4 \
                AND NOT {} AND NOT {} \
                AND CASE WHEN $5 THEN {} ELSE NOT {PLAN_CHANGED_SQL} END \
             FROM journeys j WHERE j.id = $3",
            regular_plan::owner_picked_sql("j.id"),
            regular_journeys::occurrence_started_sql("j", "$1", "$2"),
            regular_plan::sweep_trains_kept_sql("j"),
        ))
        .bind(now)
        .bind(regular_journeys::london_date(now))
        .bind(journey_id)
        .bind(candidate.regular_planned_at)
        .bind(candidate.only_withdrawn)
        .fetch_optional(&mut *tx)
        .await?
        .unwrap_or(false);
    }
    if !as_read || regular_plan::read_edits(&mut *tx, journey_id).await? != *edits {
        tx.rollback().await?;
        return Ok(Outcome::Skipped);
    }

    let loose_tickets = unmatch_withdrawn(&mut tx, candidate, now).await?;
    if candidate.only_withdrawn && loose_tickets.is_none() {
        tx.rollback().await?;
        return Ok(Outcome::Skipped);
    }
    // Kept to tell the day's own legs from its owner's, for another train of
    // it withdrawn later.
    let own: Option<Json<Vec<i64>>> =
        sqlx::query_scalar("SELECT regular_plan -> 'sweepLegIds' FROM journeys WHERE id = $1")
            .bind(journey_id)
            .fetch_one(&mut *tx)
            .await?;
    regular_plan::write(
        &mut tx,
        journey_id,
        &StoredPlan {
            sweep_leg_ids: own.map(|Json(ids)| ids).unwrap_or_default(),
            loose_tickets,
            no_trains,
            ..StoredPlan::default()
        },
        "no_service",
        Some(marker),
        now,
    )
    .await?;
    tx.commit().await?;
    Ok(Outcome::NoService)
}

#[expect(
    clippy::too_many_lines,
    reason = "linear: the steps of the module doc, in order"
)]
async fn plan_occurrence(
    app: &App,
    candidate: &Candidate,
    marker: &str,
    now: DateTime<Utc>,
) -> anyhow::Result<Outcome> {
    let date = candidate.service_date;
    let published =
        crate::data::queries::schedule_destination_departures_published_for(&app.database, date)
            .await?
            && regular_plan::calls_published(&app.database, date).await?;
    if !published {
        return mark_pending(app, candidate, marker, now).await;
    }
    let edits = regular_plan::read_edits(&app.database, candidate.journey_id).await?;
    if candidate.only_withdrawn {
        return give_up(app, candidate, &edits, None, marker, now).await;
    }
    // Whether the trains the sweep committed all still run: `None` with none.
    let running = if candidate.regular_plan_status.as_deref() == Some("committed") {
        match regular_plan::committed_trains(&app.database, candidate.journey_id).await? {
            Some(trains) if !trains.is_empty() => {
                Some(regular_plan::trains_run(&app.database, &trains).await?)
            }
            _ => None,
        }
    } else {
        None
    };
    // A day with no way there can still have another of its trains.
    let withdrawn = running == Some(false)
        || (candidate.regular_plan_status.as_deref() == Some("no_service")
            && candidate.has_withdrawn);
    let Some(target_at) = target_instant(date, candidate.target_time, candidate.target_day_offset)
    else {
        return mark_pending(app, candidate, marker, now).await;
    };
    // A target already behind us: nothing to plan for (an arrive-by can
    // still be planned until then).
    if target_at <= now {
        return mark_pending(app, candidate, marker, now).await;
    }
    let options: PlanOptions =
        regular_journeys::decode_stored(candidate.plan_options.clone()).unwrap_or_default();
    let usual: Option<UsualItinerary> =
        regular_journeys::decode_stored(candidate.usual_itinerary.clone());
    let minutes = candidate.target_time.hour() * 60 + candidate.target_time.minute();
    let time = if candidate.target_kind == "arrive_by" {
        TimeBound::ArriveBy(minutes)
    } else {
        TimeBound::DepartAfter(minutes)
    };
    let mut query = match crate::routes::trips::regular_plan_query(
        app,
        &candidate.origin_crs,
        &candidate.destination_crs,
        date,
        time,
        u8::try_from(candidate.target_day_offset).unwrap_or(0),
        &options,
    )
    .await
    {
        Ok(query) => query,
        Err(reason) => {
            tracing::info!(
                journey_id = candidate.journey_id,
                reason,
                "regular plan sweep: the plan options can't be planned"
            );
            return mark_pending(app, candidate, marker, now).await;
        }
    };
    let template: Option<UsualItinerary> =
        regular_journeys::decode_stored(candidate.template_itinerary.clone());
    query.change_limit = change_limit(&options, usual.as_ref(), template.as_ref());
    let Some(itineraries) =
        crate::routes::regular_plan::departures(app, query.clone(), ReplanSlot::Regular)
            .await
            .map_err(|(status, message)| anyhow::anyhow!("plan failed ({status}): {message}"))?
    else {
        // No graph for the date: unpublished after all.
        return mark_pending(app, candidate, marker, now).await;
    };
    let planned = crate::routes::regular_plan::plan_options(app, &itineraries, date, now).await;
    let nothing_to_decide = planned.is_empty() && !itineraries.is_empty();
    // Chosen as the day's whole way, then without what the owner deleted.
    let auto = candidate.default_match_mode == "auto";
    let day = regular_plan::read_day(&app.database, candidate.journey_id).await?;
    let named = edits.with_names(&app.database).await;
    let mut options: Vec<(PlanOption, PlanOption)> = planned
        .into_iter()
        .filter_map(|option| {
            let fitted = option.fit(&named, &day)?;
            Some((option, fitted))
        })
        .collect();
    if auto
        && !edits.added.is_empty()
        && options
            .iter()
            .any(|(_, fitted)| fitted.connects(&day, &edits.added))
    {
        options.retain(|(_, fitted)| fitted.connects(&day, &edits.added));
    }
    let (options, fitted): (Vec<PlanOption>, Vec<PlanOption>) = options.into_iter().unzip();
    let Some((choice, reason, alternatives)) =
        regular_plan::choose(usual.as_ref(), &candidate.target_kind, date, &options)
    else {
        if nothing_to_decide && !withdrawn {
            // Every way there leaves too soon, or is cancelled today:
            // nothing to decide (a cancellation is a break's concern).
            return mark_pending(app, candidate, marker, now).await;
        }
        let edited = edits != OwnerEdits::default();
        let theirs = edited
            && !day
                .iter()
                .any(|leg| leg.train && !edits.added.contains(&leg.id));
        // The trains there still run, or there is no train left to plan.
        return if running == Some(true) || (theirs && running.is_none()) {
            if candidate.regular_plan_status.as_deref() == Some("committed") {
                keep(app, candidate, &edits, StoredPlan::default(), marker, now).await
            } else {
                mark_pending(app, candidate, marker, now).await
            }
        } else {
            let reason = if itineraries.is_empty() && !edited {
                no_trains(app, candidate, &query).await?
            } else {
                None
            };
            give_up(app, candidate, &edits, reason, marker, now).await
        };
    };
    let pick = |index: usize| -> PlanOption { fitted[index].clone() };
    let plan = StoredPlan {
        reason: Some(reason),
        choice: Some(pick(choice)),
        alternatives: alternatives.into_iter().map(pick).collect(),
        sweep_leg_ids: Vec::new(),
        accepted_index: None,
        loose_tickets: None,
        no_trains: None,
    };
    if !auto {
        return store(
            app,
            candidate,
            &edits,
            &plan,
            "suggested",
            marker,
            now,
            Outcome::Suggested,
        )
        .await;
    }

    // Auto mode. Already committed by the sweep, and every train still
    // runs: keep the legs, refresh the plan.
    if running == Some(true) {
        return keep(app, candidate, &edits, plan, marker, now).await;
    }
    let chosen = plan.choice.clone().unwrap_or_else(|| pick(choice));
    let mut trains = std::collections::HashMap::new();
    for (uid, train_date) in chosen.train_key() {
        let id = crate::data::trains::find_or_create_train(&app.database, &uid, train_date).await?;
        trains.insert((uid, train_date), id);
    }
    let Some(legs) = chosen.itinerary_legs(&trains) else {
        anyhow::bail!("a chosen train was not resolved");
    };
    let leg_ids: Vec<(i64,)> =
        sqlx::query_as("SELECT id FROM journey_legs WHERE journey_id = $1 ORDER BY leg_order")
            .bind(candidate.journey_id)
            .fetch_all(&app.database)
            .await?;
    let (Some((first,)), Some((last,))) = (leg_ids.first(), leg_ids.last()) else {
        return Ok(Outcome::Skipped);
    };
    let outcome = journey_replace::replace(
        &app.database,
        &Replacement {
            journey_id: candidate.journey_id,
            user_id: &candidate.user_id,
            from_leg_id: *first,
            through_leg_id: Some(*last),
            legs: &legs,
            meta: RevisionMeta {
                reason: Reason::Replace,
                cause: "regular_plan".to_string(),
                fault: "none".to_string(),
                break_id: None,
                actor: "system",
            },
            trigger_fate: "not_used",
            now,
            idempotency: None,
            freeze: Freeze::Arrived,
            regular: Some(RegularWrite {
                plan: &plan,
                status: "committed",
                marker: Some(marker),
                read_planned_at: candidate.regular_planned_at,
                read_edits: &edits,
                sweep: true,
            }),
            moved: None,
            reopen_break_id: None,
        },
    )
    .await?;
    Ok(match outcome {
        Replaced::Done { .. } => Outcome::Committed,
        _ => Outcome::Skipped,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_sweep_is_off_unless_turned_on() {
        let config = SweepConfig::default();
        assert!(!config.enabled);
        assert_eq!(config.interval_secs, 300);
        assert_eq!(config.max_occurrences_per_tick, 200);
        assert_eq!(config.morning_check_hour, 5);
    }

    #[test]
    fn a_target_in_the_missing_spring_hour_has_no_instant() {
        let date = NaiveDate::from_ymd_opt(2026, 3, 29).unwrap();
        assert!(target_instant(date, NaiveTime::from_hms_opt(1, 30, 0).unwrap(), 0).is_none());
        // In the repeated October hour, the earlier instant (BST) wins.
        let date = NaiveDate::from_ymd_opt(2026, 10, 25).unwrap();
        let at = target_instant(date, NaiveTime::from_hms_opt(1, 30, 0).unwrap(), 0).unwrap();
        assert_eq!(at.to_rfc3339(), "2026-10-25T00:30:00+00:00");
        // A day offset of 1 is the next day's clock.
        let at = target_instant(date, NaiveTime::from_hms_opt(0, 30, 0).unwrap(), 1).unwrap();
        assert_eq!(at.to_rfc3339(), "2026-10-26T00:30:00+00:00");
    }
}

#[cfg(test)]
#[path = "regular_plan_sweep_db_tests.rs"]
mod db_tests;

/// Pins [`target_instant`] around both clock changes of 2025 and 2026: a
/// repeated time is its first reading, a missing one is `None`.
#[cfg(test)]
mod dst_pinning_tests {
    use super::*;

    /// `(date, London time, day offset, instant)`.
    #[rustfmt::skip]
    const TARGETS: &[(&str, &str, i16, Option<&str>)] = &[
        ("2025-03-30", "00:00:00", 0, Some("2025-03-30T00:00:00Z")),
        ("2025-03-29", "00:00:00", 1, Some("2025-03-30T00:00:00Z")),
        ("2025-03-30", "00:30:00", 0, Some("2025-03-30T00:30:00Z")),
        ("2025-03-29", "00:30:00", 1, Some("2025-03-30T00:30:00Z")),
        ("2025-03-30", "00:59:00", 0, Some("2025-03-30T00:59:00Z")),
        ("2025-03-29", "00:59:00", 1, Some("2025-03-30T00:59:00Z")),
        ("2025-03-30", "01:00:00", 0, None),
        ("2025-03-29", "01:00:00", 1, None),
        ("2025-03-30", "01:01:00", 0, None),
        ("2025-03-29", "01:01:00", 1, None),
        ("2025-03-30", "01:30:00", 0, None),
        ("2025-03-29", "01:30:00", 1, None),
        ("2025-03-30", "01:59:00", 0, None),
        ("2025-03-29", "01:59:00", 1, None),
        ("2025-03-30", "02:00:00", 0, Some("2025-03-30T01:00:00Z")),
        ("2025-03-29", "02:00:00", 1, Some("2025-03-30T01:00:00Z")),
        ("2025-03-30", "02:01:00", 0, Some("2025-03-30T01:01:00Z")),
        ("2025-03-29", "02:01:00", 1, Some("2025-03-30T01:01:00Z")),
        ("2025-03-30", "02:30:00", 0, Some("2025-03-30T01:30:00Z")),
        ("2025-03-29", "02:30:00", 1, Some("2025-03-30T01:30:00Z")),
        ("2025-03-30", "03:00:00", 0, Some("2025-03-30T02:00:00Z")),
        ("2025-03-29", "03:00:00", 1, Some("2025-03-30T02:00:00Z")),
        ("2025-03-29", "23:30:00", 0, Some("2025-03-29T23:30:00Z")),
        ("2025-03-28", "23:30:00", 1, Some("2025-03-29T23:30:00Z")),
        ("2025-03-29", "23:59:00", 0, Some("2025-03-29T23:59:00Z")),
        ("2025-03-28", "23:59:00", 1, Some("2025-03-29T23:59:00Z")),
        ("2025-10-26", "00:00:00", 0, Some("2025-10-25T23:00:00Z")),
        ("2025-10-25", "00:00:00", 1, Some("2025-10-25T23:00:00Z")),
        ("2025-10-26", "00:30:00", 0, Some("2025-10-25T23:30:00Z")),
        ("2025-10-25", "00:30:00", 1, Some("2025-10-25T23:30:00Z")),
        ("2025-10-26", "00:59:00", 0, Some("2025-10-25T23:59:00Z")),
        ("2025-10-25", "00:59:00", 1, Some("2025-10-25T23:59:00Z")),
        ("2025-10-26", "01:00:00", 0, Some("2025-10-26T00:00:00Z")),
        ("2025-10-25", "01:00:00", 1, Some("2025-10-26T00:00:00Z")),
        ("2025-10-26", "01:01:00", 0, Some("2025-10-26T00:01:00Z")),
        ("2025-10-25", "01:01:00", 1, Some("2025-10-26T00:01:00Z")),
        ("2025-10-26", "01:30:00", 0, Some("2025-10-26T00:30:00Z")),
        ("2025-10-25", "01:30:00", 1, Some("2025-10-26T00:30:00Z")),
        ("2025-10-26", "01:59:00", 0, Some("2025-10-26T00:59:00Z")),
        ("2025-10-25", "01:59:00", 1, Some("2025-10-26T00:59:00Z")),
        ("2025-10-26", "02:00:00", 0, Some("2025-10-26T02:00:00Z")),
        ("2025-10-25", "02:00:00", 1, Some("2025-10-26T02:00:00Z")),
        ("2025-10-26", "02:01:00", 0, Some("2025-10-26T02:01:00Z")),
        ("2025-10-25", "02:01:00", 1, Some("2025-10-26T02:01:00Z")),
        ("2025-10-26", "02:30:00", 0, Some("2025-10-26T02:30:00Z")),
        ("2025-10-25", "02:30:00", 1, Some("2025-10-26T02:30:00Z")),
        ("2025-10-26", "03:00:00", 0, Some("2025-10-26T03:00:00Z")),
        ("2025-10-25", "03:00:00", 1, Some("2025-10-26T03:00:00Z")),
        ("2025-10-25", "23:30:00", 0, Some("2025-10-25T22:30:00Z")),
        ("2025-10-24", "23:30:00", 1, Some("2025-10-25T22:30:00Z")),
        ("2025-10-25", "23:59:00", 0, Some("2025-10-25T22:59:00Z")),
        ("2025-10-24", "23:59:00", 1, Some("2025-10-25T22:59:00Z")),
        ("2026-03-29", "00:00:00", 0, Some("2026-03-29T00:00:00Z")),
        ("2026-03-28", "00:00:00", 1, Some("2026-03-29T00:00:00Z")),
        ("2026-03-29", "00:30:00", 0, Some("2026-03-29T00:30:00Z")),
        ("2026-03-28", "00:30:00", 1, Some("2026-03-29T00:30:00Z")),
        ("2026-03-29", "00:59:00", 0, Some("2026-03-29T00:59:00Z")),
        ("2026-03-28", "00:59:00", 1, Some("2026-03-29T00:59:00Z")),
        ("2026-03-29", "01:00:00", 0, None),
        ("2026-03-28", "01:00:00", 1, None),
        ("2026-03-29", "01:01:00", 0, None),
        ("2026-03-28", "01:01:00", 1, None),
        ("2026-03-29", "01:30:00", 0, None),
        ("2026-03-28", "01:30:00", 1, None),
        ("2026-03-29", "01:59:00", 0, None),
        ("2026-03-28", "01:59:00", 1, None),
        ("2026-03-29", "02:00:00", 0, Some("2026-03-29T01:00:00Z")),
        ("2026-03-28", "02:00:00", 1, Some("2026-03-29T01:00:00Z")),
        ("2026-03-29", "02:01:00", 0, Some("2026-03-29T01:01:00Z")),
        ("2026-03-28", "02:01:00", 1, Some("2026-03-29T01:01:00Z")),
        ("2026-03-29", "02:30:00", 0, Some("2026-03-29T01:30:00Z")),
        ("2026-03-28", "02:30:00", 1, Some("2026-03-29T01:30:00Z")),
        ("2026-03-29", "03:00:00", 0, Some("2026-03-29T02:00:00Z")),
        ("2026-03-28", "03:00:00", 1, Some("2026-03-29T02:00:00Z")),
        ("2026-03-28", "23:30:00", 0, Some("2026-03-28T23:30:00Z")),
        ("2026-03-27", "23:30:00", 1, Some("2026-03-28T23:30:00Z")),
        ("2026-03-28", "23:59:00", 0, Some("2026-03-28T23:59:00Z")),
        ("2026-03-27", "23:59:00", 1, Some("2026-03-28T23:59:00Z")),
        ("2026-10-25", "00:00:00", 0, Some("2026-10-24T23:00:00Z")),
        ("2026-10-24", "00:00:00", 1, Some("2026-10-24T23:00:00Z")),
        ("2026-10-25", "00:30:00", 0, Some("2026-10-24T23:30:00Z")),
        ("2026-10-24", "00:30:00", 1, Some("2026-10-24T23:30:00Z")),
        ("2026-10-25", "00:59:00", 0, Some("2026-10-24T23:59:00Z")),
        ("2026-10-24", "00:59:00", 1, Some("2026-10-24T23:59:00Z")),
        ("2026-10-25", "01:00:00", 0, Some("2026-10-25T00:00:00Z")),
        ("2026-10-24", "01:00:00", 1, Some("2026-10-25T00:00:00Z")),
        ("2026-10-25", "01:01:00", 0, Some("2026-10-25T00:01:00Z")),
        ("2026-10-24", "01:01:00", 1, Some("2026-10-25T00:01:00Z")),
        ("2026-10-25", "01:30:00", 0, Some("2026-10-25T00:30:00Z")),
        ("2026-10-24", "01:30:00", 1, Some("2026-10-25T00:30:00Z")),
        ("2026-10-25", "01:59:00", 0, Some("2026-10-25T00:59:00Z")),
        ("2026-10-24", "01:59:00", 1, Some("2026-10-25T00:59:00Z")),
        ("2026-10-25", "02:00:00", 0, Some("2026-10-25T02:00:00Z")),
        ("2026-10-24", "02:00:00", 1, Some("2026-10-25T02:00:00Z")),
        ("2026-10-25", "02:01:00", 0, Some("2026-10-25T02:01:00Z")),
        ("2026-10-24", "02:01:00", 1, Some("2026-10-25T02:01:00Z")),
        ("2026-10-25", "02:30:00", 0, Some("2026-10-25T02:30:00Z")),
        ("2026-10-24", "02:30:00", 1, Some("2026-10-25T02:30:00Z")),
        ("2026-10-25", "03:00:00", 0, Some("2026-10-25T03:00:00Z")),
        ("2026-10-24", "03:00:00", 1, Some("2026-10-25T03:00:00Z")),
        ("2026-10-24", "23:30:00", 0, Some("2026-10-24T22:30:00Z")),
        ("2026-10-23", "23:30:00", 1, Some("2026-10-24T22:30:00Z")),
        ("2026-10-24", "23:59:00", 0, Some("2026-10-24T22:59:00Z")),
        ("2026-10-23", "23:59:00", 1, Some("2026-10-24T22:59:00Z")),
        ("2026-01-15", "00:00:00", 0, Some("2026-01-15T00:00:00Z")),
        ("2026-01-14", "00:00:00", 1, Some("2026-01-15T00:00:00Z")),
        ("2026-01-15", "00:30:00", 0, Some("2026-01-15T00:30:00Z")),
        ("2026-01-14", "00:30:00", 1, Some("2026-01-15T00:30:00Z")),
        ("2026-01-15", "01:30:00", 0, Some("2026-01-15T01:30:00Z")),
        ("2026-01-14", "01:30:00", 1, Some("2026-01-15T01:30:00Z")),
        ("2026-01-15", "02:30:00", 0, Some("2026-01-15T02:30:00Z")),
        ("2026-01-14", "02:30:00", 1, Some("2026-01-15T02:30:00Z")),
        ("2026-01-15", "08:22:00", 0, Some("2026-01-15T08:22:00Z")),
        ("2026-01-14", "08:22:00", 1, Some("2026-01-15T08:22:00Z")),
        ("2026-01-15", "23:59:00", 0, Some("2026-01-15T23:59:00Z")),
        ("2026-01-14", "23:59:00", 1, Some("2026-01-15T23:59:00Z")),
        ("2026-07-15", "00:00:00", 0, Some("2026-07-14T23:00:00Z")),
        ("2026-07-14", "00:00:00", 1, Some("2026-07-14T23:00:00Z")),
        ("2026-07-15", "00:30:00", 0, Some("2026-07-14T23:30:00Z")),
        ("2026-07-14", "00:30:00", 1, Some("2026-07-14T23:30:00Z")),
        ("2026-07-15", "01:30:00", 0, Some("2026-07-15T00:30:00Z")),
        ("2026-07-14", "01:30:00", 1, Some("2026-07-15T00:30:00Z")),
        ("2026-07-15", "02:30:00", 0, Some("2026-07-15T01:30:00Z")),
        ("2026-07-14", "02:30:00", 1, Some("2026-07-15T01:30:00Z")),
        ("2026-07-15", "08:22:00", 0, Some("2026-07-15T07:22:00Z")),
        ("2026-07-14", "08:22:00", 1, Some("2026-07-15T07:22:00Z")),
        ("2026-07-15", "23:59:00", 0, Some("2026-07-15T22:59:00Z")),
        ("2026-07-14", "23:59:00", 1, Some("2026-07-15T22:59:00Z")),
    ];

    #[test]
    fn target_instant_matches_the_table() {
        for &(date, time, offset, expected) in TARGETS {
            let expected: Option<DateTime<Utc>> = expected.map(|raw| raw.parse().unwrap());
            assert_eq!(
                target_instant(date.parse().unwrap(), time.parse().unwrap(), offset),
                expected,
                "{date} {time} +{offset} London"
            );
        }
    }
}
