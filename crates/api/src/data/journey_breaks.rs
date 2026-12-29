//! Journey breaks: each time a journey stops working
//! (docs/superpowers/specs/2026-10-22-mid-journey-changes-design.md §4.1,
//! §5.3, §6). At most one is open per journey (`journey_breaks_one_open`).
//!
//! The api writes them: on read of a journey page and in the break sweep
//! (a cancelled or cut-short train, a missed connection, a skipped stop).
//! "I missed this train" opens none: it only shows alternatives, and taking
//! one records the miss as a revision. A `user_missed` break is left only
//! from before that (2026-10-23) or by an Undo reopening one. The notifier only reads open ones and
//! stamps its push bookkeeping. A break ends `accepted` (the traveller took
//! an alternative), `dismissed`, `recovered` (the plan works again) or
//! `expired` (the journey is over).

use chrono::{DateTime, Utc};
use serde::Serialize;
use sqlx::PgPool;

use crate::data::journeys::{LegEnd, leg_crs_sql};
use crate::unavailable::RowBusy;

/// `journey_breaks.cause`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Cause {
    Cancelled,
    PartCancelled,
    ConnectionMissed,
    UserMissed,
    SkippedStop,
}

impl Cause {
    pub fn as_str(self) -> &'static str {
        match self {
            Cause::Cancelled => "cancelled",
            Cause::PartCancelled => "part_cancelled",
            Cause::ConnectionMissed => "connection_missed",
            Cause::UserMissed => "user_missed",
            Cause::SkippedStop => "skipped_stop",
        }
    }

    pub fn parse(text: &str) -> Option<Self> {
        Some(match text {
            "cancelled" => Cause::Cancelled,
            "part_cancelled" => Cause::PartCancelled,
            "connection_missed" => Cause::ConnectionMissed,
            "user_missed" => Cause::UserMissed,
            "skipped_stop" => Cause::SkippedStop,
            _ => return None,
        })
    }

    /// The fate of the trigger leg in the plan this break supersedes
    /// (`journey_revision_legs.fate`).
    pub fn trigger_fate(self) -> &'static str {
        match self {
            Cause::Cancelled | Cause::SkippedStop => "cancelled",
            Cause::PartCancelled => "part_cancelled",
            Cause::ConnectionMissed | Cause::UserMissed => "missed",
        }
    }

    /// The severity before suggestions are known (§6.2): a cancelled leg 3,
    /// a part-cancelled or skipped one 2, a missed connection 1.
    pub fn base_severity(self) -> i16 {
        match self {
            Cause::Cancelled => 3,
            Cause::PartCancelled | Cause::SkippedStop => 2,
            Cause::ConnectionMissed | Cause::UserMissed => 1,
        }
    }
}

/// A break's severity (§6.2) from its cause and the best suggestion: 4 with
/// no way to the destination; a missed connection whose best alternative
/// arrives more than 30 minutes after the plan is 2.
pub fn severity(cause: Cause, best_delay_minutes: Option<Option<i64>>) -> i16 {
    match best_delay_minutes {
        // Planned, and nothing found.
        Some(None) => 4,
        Some(Some(delay)) if delay > 30 => cause.base_severity().max(2),
        _ => cause.base_severity(),
    }
}

/// One `journey_breaks` row.
#[derive(Debug, Clone, PartialEq, sqlx::FromRow)]
pub struct BreakRow {
    pub id: i64,
    /// `journey_breaks.public_id` (DS-534).
    pub public_id: String,
    pub journey_id: i64,
    /// `journeys.public_id` of `journey_id` (DS-534), read in the same
    /// statement (see `BREAK_COLUMNS`).
    pub journey_public_id: String,
    pub user_id: String,
    pub detected_at: DateTime<Utc>,
    pub cause: String,
    pub fault: String,
    pub severity: i16,
    pub trigger_leg_id: Option<i64>,
    /// `journey_legs.public_id` of `trigger_leg_id` (DS-534), read in the
    /// same statement (see `BREAK_COLUMNS`); `None` with it.
    pub trigger_leg_public_id: Option<String>,
    pub trigger_trains_id: Option<i64>,
    pub break_position: i32,
    pub fingerprint: String,
    pub status: String,
    pub suggestions: Option<serde_json::Value>,
    pub suggestions_at: Option<DateTime<Utc>>,
    pub confirmations: i16,
    pub notified_at: Option<DateTime<Utc>>,
    pub notified_severity: Option<i16>,
    pub opened_at: Option<DateTime<Utc>>,
    pub opened_via: Option<String>,
    pub resolved_at: Option<DateTime<Utc>>,
    pub accepted_revision_id: Option<i64>,
}

const BREAK_COLUMNS: &str = "id, public_id, journey_id, user_id, detected_at, cause, fault, severity, \
     trigger_leg_id, trigger_trains_id, break_position, fingerprint, status, suggestions, \
     suggestions_at, confirmations, notified_at, notified_severity, opened_at, opened_via, \
     resolved_at, accepted_revision_id, \
     (SELECT j.public_id FROM journeys j WHERE j.id = journey_id) AS journey_public_id, \
     (SELECT l.public_id FROM journey_legs l WHERE l.id = trigger_leg_id) \
         AS trigger_leg_public_id";

/// A detected break, before it is stored.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Detected {
    pub cause: Cause,
    /// `operator`, `user` or `unknown`.
    pub fault: &'static str,
    pub severity: i16,
    pub trigger_leg_id: Option<i64>,
    pub trigger_trains_id: Option<i64>,
    pub break_position: i32,
    pub fingerprint: String,
}

/// The open break of a journey, if any.
pub async fn open_break(pool: &PgPool, journey_id: i64) -> anyhow::Result<Option<BreakRow>> {
    Ok(sqlx::query_as(&format!(
        "SELECT {BREAK_COLUMNS} FROM journey_breaks WHERE journey_id = $1 AND status = 'open'"
    ))
    .bind(journey_id)
    .fetch_optional(pool)
    .await?)
}

/// One break by id, scoped to its journey.
pub async fn get_break(
    pool: &PgPool,
    journey_id: i64,
    break_id: i64,
) -> anyhow::Result<Option<BreakRow>> {
    Ok(sqlx::query_as(&format!(
        "SELECT {BREAK_COLUMNS} FROM journey_breaks WHERE id = $1 AND journey_id = $2"
    ))
    .bind(break_id)
    .bind(journey_id)
    .fetch_optional(pool)
    .await?)
}

/// A plan as a judgement of it read the plan: what a change to it changes, and
/// nothing live. A judgement takes a while (boards, live times), and the
/// traveller can take another plan, or undo that, meanwhile. What it found is
/// then about a plan that is gone, so it is written only while the journey is
/// held and still has this one ([`PlanChanged`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct JudgedPlan {
    legs: Vec<JudgedLeg>,
    /// The owner's own extra minutes to change trains.
    change_extra_minutes: u32,
}

impl JudgedPlan {
    pub fn new(
        legs: &[crate::data::journeys::JourneyLegWithNamesRow],
        change_extra_minutes: u32,
    ) -> Self {
        Self {
            legs: legs.iter().map(JudgedLeg::from).collect(),
            change_extra_minutes,
        }
    }
}

/// One leg of a [`JudgedPlan`].
#[derive(Debug, Clone, PartialEq, Eq, sqlx::FromRow)]
struct JudgedLeg {
    id: i64,
    train_subscription_id: Option<i64>,
    origin_crs: Option<String>,
    destination_crs: Option<String>,
    booked_departure: Option<DateTime<Utc>>,
    booked_arrival: Option<DateTime<Utc>>,
    planned_departure: Option<DateTime<Utc>>,
    planned_arrival: Option<DateTime<Utc>>,
}

impl From<&crate::data::journeys::JourneyLegWithNamesRow> for JudgedLeg {
    fn from(leg: &crate::data::journeys::JourneyLegWithNamesRow) -> Self {
        Self {
            id: leg.id,
            train_subscription_id: leg.train_subscription_id,
            origin_crs: leg.origin_crs.clone(),
            destination_crs: leg.destination_crs.clone(),
            booked_departure: leg.booked_departure,
            booked_arrival: leg.booked_arrival,
            planned_departure: leg.planned_departure,
            planned_arrival: leg.planned_arrival,
        }
    }
}

/// A journey's plan as it is now.
pub async fn judged_plan(
    conn: &mut sqlx::PgConnection,
    journey_id: i64,
) -> anyhow::Result<JudgedPlan> {
    let legs = sqlx::query_as(JUDGED_LEGS_SQL.as_str())
        .bind(journey_id)
        .fetch_all(&mut *conn)
        .await?;
    Ok(JudgedPlan {
        legs,
        change_extra_minutes: crate::data::preferences::journey_owner_change_extra_minutes(
            conn, journey_id,
        )
        .await?,
    })
}

/// The stations as `journeys::list_legs_for_journey` reads them.
static JUDGED_LEGS_SQL: std::sync::LazyLock<String> = std::sync::LazyLock::new(|| {
    format!(
        "SELECT jl.id, jl.train_subscription_id, {origin} AS origin_crs, \
                {destination} AS destination_crs, jl.booked_departure, jl.booked_arrival, \
                jl.planned_departure, jl.planned_arrival \
         FROM journey_legs jl \
         LEFT JOIN train_subscriptions ts ON ts.id = jl.train_subscription_id \
         LEFT JOIN trains tr ON tr.id = ts.trains_id \
         WHERE jl.journey_id = $1 ORDER BY jl.leg_order",
        origin = leg_crs_sql(LegEnd::Origin, "jl", "ts", "tr"),
        destination = leg_crs_sql(LegEnd::Destination, "jl", "ts", "tr"),
    )
});

/// The journey's plan is not the one judged ([`JudgedPlan`]): nothing was
/// written, and the next read or sweep judges the plan there is now.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PlanChanged;

impl std::fmt::Display for PlanChanged {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("the journey's plan changed while it was judged")
    }
}

impl std::error::Error for PlanChanged {}

/// What [`upsert_open`] did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Upserted {
    /// A new open break.
    New,
    /// The open break, with new inputs (its suggestions are now stale).
    Changed,
    /// The open break, seen again unchanged (`confirmations` counted).
    Same,
}

/// A journey's latest break as `upsert_open` reads it: `status`, `cause`,
/// `trigger_leg_id` and `cleared_at`.
type LatestBreak = (String, String, Option<i64>, Option<DateTime<Utc>>);

/// Opens a break for `journey_id`, or updates the open one: cause, fault,
/// trigger and fingerprint follow the latest detection; the severity only
/// ever rises; with `confirm` (the sweep, not a page read),
/// `confirmations` counts consecutive detections with the same fingerprint
/// (§11: two sweeps before a push, unless cancelled).
///
/// `None` when no break is open and the journey's latest break was
/// dismissed for the same cause on the same leg ([`dismissed_alike`]) and
/// has not been cleared since ([`clear_dismissed`]: the leg recovered): the
/// traveller already said no to it, so it is not opened again (and never
/// pushed again) while the same thing stays wrong. A different cause or
/// leg opens a new one, and so does the same one once the leg has
/// recovered in between.
///
/// `None` too when the journey or its owner is gone. Their rows are locked
/// before the break's: a replacement holds the journey while it resolves or
/// reopens a break ([`resolve`], [`reopen`]), account deletion holds the
/// owner, and the break's insert needs both, so the other order could
/// deadlock.
///
/// # Errors
///
/// [`RowBusy`] when something else holds the journey or its owner for two
/// seconds, as a slow move or Undo can: a page read shouldn't wait it out
/// on a pooled connection. [`PlanChanged`] when its plan is no longer
/// `judged`. Nothing was written.
pub async fn upsert_open(
    pool: &PgPool,
    journey_id: i64,
    user_id: &str,
    judged: &JudgedPlan,
    detected: &Detected,
    confirm: bool,
) -> anyhow::Result<Option<(BreakRow, Upserted)>> {
    let mut tx = pool.begin().await?;
    let held = hold_plan(&mut tx, user_id, journey_id, judged).await;
    if !matches!(held, Ok(true)) {
        tx.rollback().await?;
        return held.map(|_| None);
    }
    let existing: Option<BreakRow> = sqlx::query_as(&format!(
        "SELECT {BREAK_COLUMNS} FROM journey_breaks WHERE journey_id = $1 AND status = 'open' \
         FOR UPDATE"
    ))
    .bind(journey_id)
    .fetch_optional(&mut *tx)
    .await?;
    if existing.is_none() {
        let latest: Option<LatestBreak> = sqlx::query_as(
            "SELECT status, cause, trigger_leg_id, cleared_at FROM journey_breaks \
             WHERE journey_id = $1 ORDER BY id DESC LIMIT 1",
        )
        .bind(journey_id)
        .fetch_optional(&mut *tx)
        .await?;
        if latest.is_some_and(|(status, cause, trigger_leg_id, cleared_at)| {
            dismissed_alike(
                &status,
                &cause,
                trigger_leg_id,
                cleared_at.is_some(),
                detected,
            )
        }) {
            tx.rollback().await?;
            return Ok(None);
        }
    }
    let outcome = match &existing {
        None => Upserted::New,
        Some(row) if row.fingerprint == detected.fingerprint => Upserted::Same,
        Some(_) => Upserted::Changed,
    };
    let row: BreakRow = match existing {
        None => {
            sqlx::query_as(&format!(
                "INSERT INTO journey_breaks \
                     (journey_id, user_id, cause, fault, severity, trigger_leg_id, \
                      trigger_trains_id, break_position, fingerprint) \
                 VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9) \
                 ON CONFLICT (journey_id) WHERE status = 'open' DO UPDATE SET \
                     confirmations = journey_breaks.confirmations \
                 RETURNING {BREAK_COLUMNS}"
            ))
            .bind(journey_id)
            .bind(user_id)
            .bind(detected.cause.as_str())
            .bind(detected.fault)
            .bind(detected.severity)
            .bind(detected.trigger_leg_id)
            .bind(detected.trigger_trains_id)
            .bind(detected.break_position)
            .bind(&detected.fingerprint)
            .fetch_one(&mut *tx)
            .await?
        }
        Some(row) => {
            sqlx::query_as(&format!(
                "UPDATE journey_breaks SET cause = $2, fault = $3, \
                     severity = GREATEST(severity, $4), trigger_leg_id = $5, \
                     trigger_trains_id = $6, break_position = $7, fingerprint = $8, \
                     confirmations = CASE WHEN fingerprint <> $8 THEN 1 \
                                          WHEN $9 THEN LEAST(confirmations + 1, 100) \
                                          ELSE confirmations END \
                 WHERE id = $1 RETURNING {BREAK_COLUMNS}"
            ))
            .bind(row.id)
            .bind(detected.cause.as_str())
            .bind(detected.fault)
            .bind(detected.severity)
            .bind(detected.trigger_leg_id)
            .bind(detected.trigger_trains_id)
            .bind(detected.break_position)
            .bind(&detected.fingerprint)
            .bind(confirm)
            .fetch_one(&mut *tx)
            .await?
        }
    };
    tx.commit().await?;
    if outcome == Upserted::New {
        metrics::counter!(
            ds_runtime::metrics::metric_name("api_journey_breaks_detected_total"),
            "cause" => detected.cause.as_str(),
            "fault" => detected.fault
        )
        .increment(1);
    }
    Ok(Some((row, outcome)))
}

/// [`hold_journey`], and that the journey's plan is still `judged`
/// ([`PlanChanged`]).
async fn hold_plan(
    tx: &mut sqlx::PgConnection,
    user_id: &str,
    journey_id: i64,
    judged: &JudgedPlan,
) -> anyhow::Result<bool> {
    if !hold_journey(&mut *tx, user_id, journey_id).await? {
        return Ok(false);
    }
    if judged_plan(&mut *tx, journey_id).await? != *judged {
        return Err(PlanChanged.into());
    }
    Ok(true)
}

/// Keeps `user_id`'s account from being deleted, and `journey_id` from being
/// changed or deleted, until `tx` ends: `false` when
/// either is gone. Waits two seconds at most for each ([`RowBusy`]); the
/// limit is for these locks only.
async fn hold_journey(
    tx: &mut sqlx::PgConnection,
    user_id: &str,
    journey_id: i64,
) -> anyhow::Result<bool> {
    sqlx::query("SET LOCAL lock_timeout = '2s'")
        .execute(&mut *tx)
        .await?;
    // The user first, as account deletion does: a new break needs them.
    if !crate::data::account::hold_account(&mut *tx, user_id)
        .await
        .map_err(RowBusy::or_other)?
    {
        return Ok(false);
    }
    let journey: Option<i64> =
        sqlx::query_scalar("SELECT id FROM journeys WHERE id = $1 FOR KEY SHARE")
            .bind(journey_id)
            .fetch_optional(&mut *tx)
            .await
            .map_err(|err| RowBusy::or_other(err.into()))?;
    sqlx::query("SET LOCAL lock_timeout TO DEFAULT")
        .execute(&mut *tx)
        .await?;
    Ok(journey.is_some())
}

/// The journey was judged on `judged` and its plan works: ends the open break
/// the caller read before it judged (`open`) as recovered, and clears a dismissed one
/// ([`clear_dismissed`]). Whether it ended one. A journey with neither is not
/// locked.
///
/// A break an Undo has just opened again keeps its row, so what the notifier
/// already told the traveller about it (`notified_severity`) still holds; ended
/// here by a judgement of the plan before the Undo, it would come back as a new
/// break and be pushed a second time.
///
/// # Errors
///
/// [`RowBusy`] and [`PlanChanged`], as [`upsert_open`].
pub async fn plan_works(
    pool: &PgPool,
    journey_id: i64,
    user_id: &str,
    judged: &JudgedPlan,
    open: Option<i64>,
) -> anyhow::Result<bool> {
    if open.is_none() {
        let dismissed: Option<bool> = sqlx::query_scalar(
            "SELECT status = 'dismissed' AND cleared_at IS NULL FROM journey_breaks \
             WHERE journey_id = $1 ORDER BY id DESC LIMIT 1",
        )
        .bind(journey_id)
        .fetch_optional(pool)
        .await?;
        if dismissed != Some(true) {
            return Ok(false);
        }
    }
    let mut tx = pool.begin().await?;
    let held = hold_plan(&mut tx, user_id, journey_id, judged).await;
    if !matches!(held, Ok(true)) {
        tx.rollback().await?;
        return held;
    }
    let ended = match open {
        Some(break_id) => resolve(&mut tx, break_id, "recovered", None, None).await?,
        None => false,
    };
    clear_dismissed(&mut *tx, journey_id).await?;
    tx.commit().await?;
    Ok(ended)
}

/// Marks a journey's latest break cleared when it is a dismissed one not
/// yet marked: the caller has just judged the journey's plan working again
/// (no break detected), so a repeat of that break is a new problem, not
/// the one the traveller dismissed. Idempotent; a page read and the sweep
/// may both call it. `true` when this call set the marker.
pub async fn clear_dismissed(
    executor: impl sqlx::PgExecutor<'_>,
    journey_id: i64,
) -> anyhow::Result<bool> {
    let result = sqlx::query(
        "UPDATE journey_breaks SET cleared_at = now() \
         WHERE id = (SELECT id FROM journey_breaks WHERE journey_id = $1 \
                      ORDER BY id DESC LIMIT 1) \
           AND status = 'dismissed' AND cleared_at IS NULL",
    )
    .bind(journey_id)
    .execute(executor)
    .await?;
    Ok(result.rows_affected() == 1)
}

/// Whether a journey's latest break (`status`, `cause`, `trigger_leg_id`,
/// `cleared`) is one the traveller dismissed for what `detected` found
/// again: the same cause on the same leg, with the leg not seen recovered
/// since (`cleared`). Its live times may have moved since (the fingerprint
/// follows them), but it is still what they said no to.
fn dismissed_alike(
    status: &str,
    cause: &str,
    trigger_leg_id: Option<i64>,
    cleared: bool,
    detected: &Detected,
) -> bool {
    status == "dismissed"
        && !cleared
        && cause == detected.cause.as_str()
        && trigger_leg_id == detected.trigger_leg_id
}

/// Stores freshly planned suggestions on an open break, and raises its
/// severity to `severity` if higher. Only while it is still about leg
/// `trigger_leg_id`: they name that leg, which a replan and its Undo replace.
pub async fn store_suggestions(
    pool: &PgPool,
    break_id: i64,
    trigger_leg_id: Option<i64>,
    suggestions: &serde_json::Value,
    severity: i16,
) -> anyhow::Result<()> {
    sqlx::query(
        "UPDATE journey_breaks SET suggestions = $2, suggestions_at = now(), \
             severity = GREATEST(severity, $3) \
         WHERE id = $1 AND status = 'open' AND trigger_leg_id IS NOT DISTINCT FROM $4",
    )
    .bind(break_id)
    .bind(suggestions)
    .bind(severity)
    .bind(trigger_leg_id)
    .execute(pool)
    .await?;
    Ok(())
}

/// Stamps `opened_at` (and how) the first time the owner opens a break.
/// `true` when this call stamped it.
pub async fn stamp_opened(pool: &PgPool, break_id: i64, via: &str) -> anyhow::Result<bool> {
    let result = sqlx::query(
        "UPDATE journey_breaks SET opened_at = now(), opened_via = $2 \
         WHERE id = $1 AND opened_at IS NULL",
    )
    .bind(break_id)
    .bind(via)
    .execute(pool)
    .await?;
    Ok(result.rows_affected() == 1)
}

/// Ends an open break on the caller's transaction. `true` when it was
/// open.
pub async fn resolve(
    conn: &mut sqlx::PgConnection,
    break_id: i64,
    status: &str,
    accepted_revision_id: Option<i64>,
    dismiss_reason: Option<&str>,
) -> anyhow::Result<bool> {
    resolve_as(
        conn,
        break_id,
        None,
        status,
        accepted_revision_id,
        dismiss_reason,
    )
    .await
}

/// [`resolve`] for a user-initiated change: the `UPDATE` itself requires
/// the break to belong to `owner_user_id`, so the route's own ownership
/// check cannot be bypassed by a race or a later refactor.
pub async fn resolve_for_owner(
    conn: &mut sqlx::PgConnection,
    break_id: i64,
    owner_user_id: &str,
    status: &str,
    dismiss_reason: Option<&str>,
) -> anyhow::Result<bool> {
    resolve_as(
        conn,
        break_id,
        Some(owner_user_id),
        status,
        None,
        dismiss_reason,
    )
    .await
}

async fn resolve_as(
    conn: &mut sqlx::PgConnection,
    break_id: i64,
    owner_user_id: Option<&str>,
    status: &str,
    accepted_revision_id: Option<i64>,
    dismiss_reason: Option<&str>,
) -> anyhow::Result<bool> {
    let result = sqlx::query(
        "UPDATE journey_breaks SET status = $2, resolved_at = now(), \
             accepted_revision_id = COALESCE($3, accepted_revision_id), \
             dismiss_reason = COALESCE($4, dismiss_reason) \
         WHERE id = $1 AND status = 'open' AND ($5::text IS NULL OR user_id = $5)",
    )
    .bind(break_id)
    .bind(status)
    .bind(accepted_revision_id)
    .bind(dismiss_reason)
    .bind(owner_user_id)
    .execute(&mut *conn)
    .await?;
    let resolved = result.rows_affected() == 1;
    if resolved {
        metrics::counter!(
            ds_runtime::metrics::metric_name("api_journey_breaks_resolved_total"),
            "status" => status.to_string()
        )
        .increment(1);
    }
    Ok(resolved)
}

/// Reopens break `break_id` after an Undo (§8.3): the plan it was accepted
/// for is gone again. Only when no other break is open for the journey,
/// whose row the caller holds.
pub async fn reopen(conn: &mut sqlx::PgConnection, break_id: i64) -> anyhow::Result<bool> {
    let result = sqlx::query(
        "UPDATE journey_breaks b SET status = 'open', resolved_at = NULL, \
             accepted_revision_id = NULL \
         WHERE b.id = $1 AND b.status = 'accepted' \
           AND NOT EXISTS (SELECT 1 FROM journey_breaks o \
                            WHERE o.journey_id = b.journey_id AND o.status = 'open')",
    )
    .bind(break_id)
    .execute(&mut *conn)
    .await?;
    Ok(result.rows_affected() == 1)
}

/// Whether the owner turned suggestion pushes off (`notification_preferences`;
/// no row means on).
pub async fn journey_suggestions_enabled(pool: &PgPool, user_id: &str) -> anyhow::Result<bool> {
    let row: Option<(bool,)> = sqlx::query_as(
        "SELECT journey_suggestions FROM notification_preferences WHERE user_id = $1",
    )
    .bind(user_id)
    .fetch_optional(pool)
    .await?;
    Ok(row.is_none_or(|(on,)| on))
}

/// Sets the owner's suggestion push switch.
pub async fn set_journey_suggestions(
    pool: &PgPool,
    user_id: &str,
    enabled: bool,
) -> anyhow::Result<()> {
    sqlx::query(
        "INSERT INTO notification_preferences (user_id, journey_suggestions) VALUES ($1, $2) \
         ON CONFLICT (user_id) DO UPDATE SET journey_suggestions = $2, updated_at = now()",
    )
    .bind(user_id)
    .bind(enabled)
    .execute(pool)
    .await?;
    Ok(())
}

/// Mutes or unmutes suggestion pushes for one of `user_id`'s journeys.
/// `false` when it is not theirs.
pub async fn set_suggestions_muted(
    pool: &PgPool,
    journey_id: i64,
    user_id: &str,
    muted: bool,
) -> anyhow::Result<bool> {
    let result =
        sqlx::query("UPDATE journeys SET suggestions_muted = $3 WHERE id = $1 AND user_id = $2")
            .bind(journey_id)
            .bind(user_id)
            .bind(muted)
            .execute(pool)
            .await?;
    Ok(result.rows_affected() == 1)
}

/// Whether a journey's suggestion pushes are muted.
pub async fn suggestions_muted(pool: &PgPool, journey_id: i64) -> anyhow::Result<bool> {
    let row: Option<(bool,)> =
        sqlx::query_as("SELECT suggestions_muted FROM journeys WHERE id = $1")
            .bind(journey_id)
            .fetch_optional(pool)
            .await?;
    Ok(row.is_some_and(|(muted,)| muted))
}

/// When the window to say a leg of service date `service_date` went wrong
/// closes: 04:00 London the morning after that date, the rule
/// [`expire_finished`] ends breaks by. `None` only for a date the calendar
/// cannot add a day to.
pub fn miss_window_closes_at(service_date: chrono::NaiveDate) -> Option<DateTime<Utc>> {
    let morning = service_date
        .succ_opt()?
        .and_time(chrono::NaiveTime::from_hms_opt(4, 0, 0)?);
    crate::data::eta_blend::london_to_utc(morning)
}

/// Whether the traveller may still say a leg of service date
/// `service_date` went wrong (missed, cancelled, a connection missed) at
/// `now`: until 04:00 London the morning after the date, whatever the
/// train did (docs/journey-breaks.md, "I missed this train"). A leg whose
/// window cannot be worked out counts as closed.
pub fn miss_window_open(service_date: chrono::NaiveDate, now: DateTime<Utc>) -> bool {
    miss_window_closes_at(service_date).is_some_and(|closes| now < closes)
}

/// One leg as [`leg_arrivals`] reads it.
#[derive(Debug, Clone, PartialEq, Eq, sqlx::FromRow)]
pub struct LegArrival {
    pub id: i64,
    pub service_date: chrono::NaiveDate,
    /// An untracked leg whose planned arrival has passed, or a train leg
    /// whose train reached its alighting station, by `travel_order`'s
    /// rule. Says nothing about a cancelled train: see [`Self::travelled`].
    pub arrived: bool,
    /// The leg's train is cancelled (`train_current_state.status`).
    pub cancelled: bool,
}

impl LegArrival {
    /// Frozen for ordering and break detection (§11): arrived, and not a
    /// cancelled train still inside its miss window. A cancelled train
    /// never ran to its destination, so its timetabled arrival passing is
    /// no reason to stop offering another way while the window is open.
    pub fn travelled(&self, now: DateTime<Utc>) -> bool {
        self.arrived && !(self.cancelled && miss_window_open(self.service_date, now))
    }

    /// The train ran to the leg's alighting station: arrived and not
    /// cancelled. What a missed-train request reports to the app as
    /// `arrived` (a fact for a confirmation, never a refusal).
    pub fn train_ran(&self) -> bool {
        self.arrived && !self.cancelled
    }
}

/// Each of `leg_ids` judged at `now`: whether it has arrived, by
/// `travel_order`'s rule, and whether its train is cancelled.
pub async fn leg_arrivals(
    conn: &mut sqlx::PgConnection,
    leg_ids: &[i64],
    now: DateTime<Utc>,
) -> anyhow::Result<Vec<LegArrival>> {
    if leg_ids.is_empty() {
        return Ok(Vec::new());
    }
    let arrived = crate::data::travel_order::train_arrived_sql_at(
        "tr.id",
        "tr.train_uid",
        "tr.service_date",
        "COALESCE(jl.destination_crs, ts.pin_destination_crs, tr.destination_crs)",
        "cs.delay_minutes",
        "$2::timestamptz",
    );
    let sql = format!(
        "SELECT jl.id, jl.service_date, \
                (CASE \
                    WHEN jl.kind = 'untracked' THEN COALESCE(jl.planned_arrival <= $2::timestamptz, FALSE) \
                    WHEN tr.id IS NULL THEN FALSE \
                    ELSE {arrived} END) AS arrived, \
                COALESCE(jl.kind <> 'untracked' AND cs.status = 'cancelled', FALSE) AS cancelled \
         FROM journey_legs jl \
         LEFT JOIN train_subscriptions ts ON ts.id = jl.train_subscription_id \
         LEFT JOIN trains tr ON tr.id = ts.trains_id \
         LEFT JOIN train_current_state cs ON cs.trains_id = tr.id \
         WHERE jl.id = ANY($1)"
    );
    Ok(sqlx::query_as(&sql)
        .bind(leg_ids)
        .bind(now)
        .fetch_all(&mut *conn)
        .await?)
}

/// The legs of `leg_ids` that are already travelled (frozen, §11) at `now`:
/// see [`LegArrival::travelled`].
pub async fn travelled_legs(
    conn: &mut sqlx::PgConnection,
    leg_ids: &[i64],
    now: DateTime<Utc>,
) -> anyhow::Result<Vec<i64>> {
    Ok(leg_arrivals(conn, leg_ids, now)
        .await?
        .into_iter()
        .filter(|leg| leg.travelled(now))
        .map(|leg| leg.id)
        .collect())
}

/// Ends open breaks whose journey is over (§11): every leg dated before
/// yesterday, or the last leg's service date ended more than four hours
/// ago in London (04:00 the next morning). Returns how many.
pub async fn expire_finished(pool: &PgPool) -> anyhow::Result<u64> {
    let result = sqlx::query(
        "UPDATE journey_breaks b SET status = 'expired', resolved_at = now() \
         WHERE b.status = 'open' \
           AND NOT EXISTS ( \
               SELECT 1 FROM journey_legs jl WHERE jl.journey_id = b.journey_id \
                 AND (jl.service_date + 1)::timestamp + INTERVAL '4 hours' \
                     > (now() AT TIME ZONE 'Europe/London'))",
    )
    .execute(pool)
    .await?;
    if result.rows_affected() > 0 {
        metrics::counter!(
            ds_runtime::metrics::metric_name("api_journey_breaks_resolved_total"),
            "status" => "expired"
        )
        .increment(result.rows_affected());
    }
    Ok(result.rows_affected())
}

/// What detection needs to know about one leg besides its timing.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
#[expect(
    clippy::struct_excessive_bools,
    reason = "independent facts about one leg, read field by field"
)]
pub struct LegFacts {
    pub leg_id: i64,
    pub is_train: bool,
    pub trains_id: Option<i64>,
    /// The whole train is cancelled (TRUST `cancelled`).
    pub whole_cancelled: bool,
    /// The train no longer calls at the leg's boarding or alighting stop
    /// (the departure board says so).
    pub skipped: bool,
    /// Already travelled: frozen, never a break (§11). A cancelled train
    /// is not travelled while its miss window is open.
    pub travelled: bool,
    /// The train ran to the leg's alighting station ([`LegArrival::train_ran`]):
    /// a fact for the app, not a freeze.
    pub arrived: bool,
}

/// A break found by [`detect`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Detection {
    pub cause: Cause,
    /// Index of the first leg that no longer works.
    pub index: usize,
    pub trigger_leg_id: i64,
    pub trigger_trains_id: Option<i64>,
}

/// The first leg, after the travelled ones, that no longer works (§4.2):
/// a cancelled train, a train cut short or starting late so it misses the
/// leg's stops, a skipped stop, or a connection onto it missed on live
/// times and minimum change times. Pure. "At risk" is not a break.
pub fn detect(
    legs: &[LegFacts],
    timings: &[crate::data::journey_feasibility::LegTiming],
    connections: &[Option<crate::data::journey_feasibility::LegConnection>],
) -> Option<Detection> {
    use crate::data::journey_feasibility::{ConnectionState, LegTiming};
    for (index, leg) in legs.iter().enumerate() {
        if leg.travelled || !leg.is_train {
            continue;
        }
        let served = match timings.get(index) {
            Some(LegTiming::Train(timing)) => timing.served,
            _ => true,
        };
        let cause = if leg.whole_cancelled {
            Some(Cause::Cancelled)
        } else if !served {
            Some(Cause::PartCancelled)
        } else if leg.skipped {
            Some(Cause::SkippedStop)
        } else if connections
            .get(index)
            .and_then(Option::as_ref)
            .is_some_and(|c| c.state == ConnectionState::Missed)
        {
            Some(Cause::ConnectionMissed)
        } else {
            None
        };
        if let Some(cause) = cause {
            return Some(Detection {
                cause,
                index,
                trigger_leg_id: leg.leg_id,
                trigger_trains_id: leg.trains_id,
            });
        }
    }
    None
}

/// The leg a `connection_missed` break holds for the hysteresis rule
/// ([`crate::data::journey_feasibility::JourneyTimings::hold_missed`]):
/// the open break's trigger leg when it is a `connection_missed` one, else,
/// with no break open, the journey's latest break's when that is a
/// `connection_missed` one the traveller dismissed and the leg has not been
/// seen recovered from since (`cleared_at` unset, see [`clear_dismissed`]).
pub async fn held_connection_leg(pool: &PgPool, journey_id: i64) -> anyhow::Result<Option<i64>> {
    let latest: Option<LatestBreak> = sqlx::query_as(
        "SELECT status, cause, trigger_leg_id, cleared_at FROM journey_breaks \
         WHERE journey_id = $1 ORDER BY (status = 'open') DESC, id DESC LIMIT 1",
    )
    .bind(journey_id)
    .fetch_optional(pool)
    .await?;
    Ok(latest.and_then(|(status, cause, leg, cleared_at)| {
        held_leg(&status, &cause, leg, cleared_at.is_some())
    }))
}

/// [`held_connection_leg`]'s rule on the break it read (`status`, `cause`,
/// `trigger_leg_id`, `cleared`). Pure.
fn held_leg(status: &str, cause: &str, leg: Option<i64>, cleared: bool) -> Option<i64> {
    let holds = cause == Cause::ConnectionMissed.as_str()
        && (status == "open" || (status == "dismissed" && !cleared));
    leg.filter(|_| holds)
}

/// Applies the hysteresis rule (DS-638) to a journey's freshly judged
/// `timings` before anything reads their states: the change onto the leg a
/// `connection_missed` break holds ([`held_connection_leg`]) stays missed
/// while it works by less than
/// [`crate::data::journey_feasibility::RECOVERY_MARGIN_MINUTES`]. With the
/// tight rules off it reads nothing and changes nothing. Best effort: a
/// failed read applies no hold. `legs`: the journey's leg ids, in order.
pub async fn apply_hysteresis(
    pool: &PgPool,
    journey_id: i64,
    legs: &[i64],
    timings: &mut crate::data::journey_feasibility::JourneyTimings,
) {
    if !timings.rules.tight {
        return;
    }
    let held = match held_connection_leg(pool, journey_id).await {
        Ok(held) => held,
        Err(err) => {
            tracing::warn!(error = ?err, journey_id, "could not read the journey's breaks for the hysteresis rule");
            return;
        }
    };
    if let Some(index) = held.and_then(|leg| legs.iter().position(|id| *id == leg))
        && timings.hold_missed(index)
    {
        metrics::counter!(ds_runtime::metrics::metric_name(
            "api_journey_connection_held_total"
        ))
        .increment(1);
    }
}

/// Who missed a train the traveller marked missed (§4.2, §14 Q5: the data
/// decides): the railway when the change onto it no longer worked on live
/// times, else the traveller.
pub fn user_missed_fault(
    connection_onto: Option<&crate::data::journey_feasibility::LegConnection>,
) -> &'static str {
    use crate::data::journey_feasibility::ConnectionState;
    // A tight change (DS-638) did not work on live times either: the railway's.
    if connection_onto
        .is_some_and(|c| matches!(c.state, ConnectionState::Missed | ConnectionState::Tight))
    {
        "operator"
    } else {
        "user"
    }
}

/// A break's fingerprint (§5.4): its position and cause, and the live
/// departure and arrival minute of every train leg from it on. Planned
/// suggestions are stale once it changes.
pub fn fingerprint(
    cause: Cause,
    index: usize,
    timings: &[crate::data::journey_feasibility::LegTiming],
) -> String {
    use sha2::{Digest, Sha256};
    use std::fmt::Write as _;
    let mut text = format!("{index}|{}", cause.as_str());
    for timing in timings.iter().skip(index) {
        if let crate::data::journey_feasibility::LegTiming::Train(t) = timing {
            let _ = write!(
                text,
                "|{}:{}:{}:{}",
                t.uid,
                crate::data::journey_feasibility::floor_minute(t.live_dep),
                crate::data::journey_feasibility::floor_minute(t.live_arr),
                t.served
            );
        }
    }
    let digest = Sha256::digest(text.as_bytes());
    format!("{digest:x}")[..16].to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_connection_missed_break_still_standing_holds_its_leg() {
        assert_eq!(
            held_leg("open", "connection_missed", Some(7), false),
            Some(7)
        );
        assert_eq!(
            held_leg("dismissed", "connection_missed", Some(7), false),
            Some(7)
        );
        // Seen recovered since it was dismissed: nothing held.
        assert_eq!(
            held_leg("dismissed", "connection_missed", Some(7), true),
            None
        );
        for status in ["recovered", "accepted", "expired"] {
            assert_eq!(held_leg(status, "connection_missed", Some(7), false), None);
        }
        for cause in ["cancelled", "part_cancelled", "skipped_stop", "user_missed"] {
            assert_eq!(held_leg("open", cause, Some(7), false), None, "{cause}");
        }
        assert_eq!(held_leg("open", "connection_missed", None, false), None);
    }

    #[test]
    fn severity_follows_the_cause_and_the_best_alternative() {
        assert_eq!(severity(Cause::ConnectionMissed, None), 1);
        assert_eq!(severity(Cause::ConnectionMissed, Some(Some(12))), 1);
        assert_eq!(severity(Cause::ConnectionMissed, Some(Some(45))), 2);
        assert_eq!(severity(Cause::PartCancelled, Some(Some(5))), 2);
        assert_eq!(severity(Cause::Cancelled, Some(Some(5))), 3);
        assert_eq!(severity(Cause::Cancelled, Some(None)), 4);
    }

    fn timing(
        uid: &str,
        dep: i64,
        arr: i64,
        served: bool,
    ) -> crate::data::journey_feasibility::LegTiming {
        use chrono::TimeZone;
        let at = |m: i64| {
            Utc.with_ymd_and_hms(2026, 10, 22, 8, 0, 0).unwrap() + chrono::Duration::minutes(m)
        };
        crate::data::journey_feasibility::LegTiming::Train(
            crate::data::journey_feasibility::TrainLegTiming {
                uid: uid.to_string(),
                date: chrono::NaiveDate::from_ymd_opt(2026, 10, 22).unwrap(),
                board_crs: "KGX".to_string(),
                board_tiploc: "KNGX".to_string(),
                alight_crs: "YRK".to_string(),
                sched_dep: at(dep),
                live_dep: at(dep),
                sched_arr: at(arr),
                live_arr: at(arr),
                served,
                departed: false,
            },
        )
    }

    #[expect(
        clippy::unnecessary_wraps,
        reason = "the shape `connections` takes, so call sites read as data"
    )]
    fn connection(
        state: crate::data::journey_feasibility::ConnectionState,
    ) -> Option<crate::data::journey_feasibility::LegConnection> {
        Some(crate::data::journey_feasibility::LegConnection {
            gap_minutes: Some(-3),
            minimum_change_minutes: Some(5),
            state,
            relies_on_late_departure: None,
            next_timetabled: None,
            extra_minutes: None,
        })
    }

    fn day(y: i32, m: u32, d: u32) -> chrono::NaiveDate {
        chrono::NaiveDate::from_ymd_opt(y, m, d).unwrap()
    }

    #[test]
    fn the_miss_window_closes_at_four_the_morning_after_the_service_date() {
        use chrono::TimeZone;
        // BST: 04:00 London is 03:00 UTC.
        let date = day(2026, 7, 10);
        let closes = Utc.with_ymd_and_hms(2026, 7, 11, 3, 0, 0).unwrap();
        assert_eq!(miss_window_closes_at(date), Some(closes));
        assert!(miss_window_open(
            date,
            closes - chrono::Duration::minutes(1)
        ));
        assert!(!miss_window_open(date, closes));
        // Long after the train has run: still open on the day itself.
        assert!(miss_window_open(
            date,
            Utc.with_ymd_and_hms(2026, 7, 10, 22, 0, 0).unwrap()
        ));
        // GMT: 04:00 London is 04:00 UTC.
        let winter = day(2026, 12, 10);
        assert_eq!(
            miss_window_closes_at(winter),
            Some(Utc.with_ymd_and_hms(2026, 12, 11, 4, 0, 0).unwrap())
        );
    }

    #[test]
    fn the_miss_window_holds_across_the_clock_changes() {
        use chrono::TimeZone;
        // Clocks go forward at 01:00 UTC on 2026-03-29 (the night of the
        // 28th): 04:00 London on the 29th is 03:00 UTC.
        assert_eq!(
            miss_window_closes_at(day(2026, 3, 28)),
            Some(Utc.with_ymd_and_hms(2026, 3, 29, 3, 0, 0).unwrap())
        );
        // Clocks go back at 01:00 UTC on 2026-10-25: 04:00 London on the
        // 25th is 04:00 UTC, and the 25th's own window ends on the 26th.
        assert_eq!(
            miss_window_closes_at(day(2026, 10, 24)),
            Some(Utc.with_ymd_and_hms(2026, 10, 25, 4, 0, 0).unwrap())
        );
        assert_eq!(
            miss_window_closes_at(day(2026, 10, 25)),
            Some(Utc.with_ymd_and_hms(2026, 10, 26, 4, 0, 0).unwrap())
        );
    }

    #[test]
    fn a_cancelled_train_is_not_travelled_while_its_window_is_open() {
        use chrono::TimeZone;
        let date = day(2026, 7, 10);
        let inside = Utc.with_ymd_and_hms(2026, 7, 10, 20, 0, 0).unwrap();
        let after = Utc.with_ymd_and_hms(2026, 7, 11, 3, 0, 0).unwrap();
        let cancelled = LegArrival {
            id: 1,
            service_date: date,
            arrived: true,
            cancelled: true,
        };
        assert!(!cancelled.travelled(inside));
        assert!(!cancelled.train_ran());
        assert!(cancelled.travelled(after));
        // A train that ran stays travelled, window or not, and ran.
        let ran = LegArrival {
            cancelled: false,
            ..cancelled
        };
        assert!(ran.travelled(inside));
        assert!(ran.train_ran());
        // Not arrived: never travelled.
        let under_way = LegArrival {
            arrived: false,
            ..ran
        };
        assert!(!under_way.travelled(after));
    }

    fn facts(leg_id: i64) -> LegFacts {
        LegFacts {
            leg_id,
            is_train: true,
            trains_id: Some(leg_id * 10),
            ..LegFacts::default()
        }
    }

    #[test]
    fn detection_finds_the_first_leg_that_no_longer_works() {
        use crate::data::journey_feasibility::ConnectionState;
        let timings = vec![timing("A", 0, 60, true), timing("B", 62, 120, true)];
        // A missed connection onto leg 2.
        let found = detect(
            &[facts(1), facts(2)],
            &timings,
            &[None, connection(ConnectionState::Missed)],
        )
        .unwrap();
        assert_eq!(
            (
                found.cause,
                found.index,
                found.trigger_leg_id,
                found.trigger_trains_id
            ),
            (Cause::ConnectionMissed, 1, 2, Some(20))
        );
        // At risk is not a break.
        assert_eq!(
            detect(
                &[facts(1), facts(2)],
                &timings,
                &[None, connection(ConnectionState::AtRisk)]
            ),
            None
        );
        // A tight connection (DS-638: its train has not left) is no break, so
        // no push; the same change with its train gone is missed and is one.
        assert_eq!(
            detect(
                &[facts(1), facts(2)],
                &timings,
                &[None, connection(ConnectionState::Tight)]
            ),
            None
        );
        assert_eq!(
            detect(
                &[facts(1), facts(2)],
                &timings,
                &[None, connection(ConnectionState::Missed)]
            )
            .map(|d| d.cause),
            Some(Cause::ConnectionMissed)
        );
        // A cancelled first leg comes first; a travelled one never counts.
        let mut cancelled = facts(1);
        cancelled.whole_cancelled = true;
        assert_eq!(
            detect(&[cancelled.clone(), facts(2)], &timings, &[None, None]).map(|d| d.cause),
            Some(Cause::Cancelled)
        );
        cancelled.travelled = true;
        assert_eq!(
            detect(&[cancelled, facts(2)], &timings, &[None, None]),
            None
        );
        // Cut short so it misses the leg's stops; a skipped stop.
        let cut = vec![timing("A", 0, 60, false)];
        assert_eq!(
            detect(&[facts(1)], &cut, &[None]).map(|d| d.cause),
            Some(Cause::PartCancelled)
        );
        let mut skipped = facts(1);
        skipped.skipped = true;
        assert_eq!(
            detect(&[skipped], &timings, &[None]).map(|d| d.cause),
            Some(Cause::SkippedStop)
        );
    }

    #[test]
    fn the_data_decides_who_missed_the_train() {
        use crate::data::journey_feasibility::ConnectionState;
        assert_eq!(
            user_missed_fault(connection(ConnectionState::Tight).as_ref()),
            "operator"
        );
        assert_eq!(
            user_missed_fault(connection(ConnectionState::Missed).as_ref()),
            "operator"
        );
        assert_eq!(
            user_missed_fault(connection(ConnectionState::Ok).as_ref()),
            "user"
        );
        assert_eq!(user_missed_fault(None), "user");
    }

    #[test]
    fn the_fingerprint_follows_live_times_from_the_break_on() {
        let before = vec![timing("A", 0, 60, true), timing("B", 62, 120, true)];
        let mut later_first = before.clone();
        later_first[0] = timing("A", 5, 65, true);
        let mut later_second = before.clone();
        later_second[1] = timing("B", 70, 128, true);
        let base = fingerprint(Cause::ConnectionMissed, 1, &before);
        assert_eq!(base.len(), 16);
        // Leg 1 is before the break: no change.
        assert_eq!(fingerprint(Cause::ConnectionMissed, 1, &later_first), base);
        assert_ne!(fingerprint(Cause::ConnectionMissed, 1, &later_second), base);
        assert_ne!(fingerprint(Cause::Cancelled, 1, &before), base);
    }

    #[test]
    fn only_an_uncleared_dismissal_of_the_same_cause_on_the_same_leg_holds_a_break_back() {
        let detected = Detected {
            cause: Cause::Cancelled,
            fault: "operator",
            severity: 3,
            trigger_leg_id: Some(7),
            trigger_trains_id: Some(70),
            break_position: 1,
            fingerprint: "f".to_string(),
        };
        let held =
            |status, cause, leg, cleared| dismissed_alike(status, cause, leg, cleared, &detected);
        assert!(held("dismissed", "cancelled", Some(7), false));
        assert!(!held("dismissed", "cancelled", Some(7), true));
        assert!(!held("recovered", "cancelled", Some(7), false));
        assert!(!held("accepted", "cancelled", Some(7), false));
        assert!(!held("dismissed", "connection_missed", Some(7), false));
        assert!(!held("dismissed", "cancelled", Some(8), false));
    }

    #[test]
    fn causes_round_trip_and_name_the_trigger_fate() {
        for cause in [
            Cause::Cancelled,
            Cause::PartCancelled,
            Cause::ConnectionMissed,
            Cause::UserMissed,
            Cause::SkippedStop,
        ] {
            assert_eq!(Cause::parse(cause.as_str()), Some(cause));
        }
        assert_eq!(Cause::UserMissed.trigger_fate(), "missed");
        assert_eq!(Cause::Cancelled.trigger_fate(), "cancelled");
        assert_eq!(Cause::parse("nope"), None);
    }
}
