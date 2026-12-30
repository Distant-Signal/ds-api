//! Journey revisions: append-only snapshots of a journey's whole plan
//! (docs/superpowers/specs/2026-10-22-mid-journey-changes-design.md §4).
//!
//! `journey_legs` is the current plan; a revision is the whole plan at one
//! moment, with its legs denormalised (train UID, date, stations, booked
//! public times, ticket ids) so it outlives the subscriptions and `trains`
//! rows a later change or retention deletes.
//!
//! - **Revision 1 is the booked plan.** Every journey-creating path writes
//!   it in its own transaction ([`record_plan_change`]), and every planning
//!   edit (pick or change a train, add, insert, remove or edit a leg)
//!   refreshes it while the journey has not started, has never broken and no
//!   train of the plan has live data yet ([`has_live_data`]; §4.3). A
//!   refresh keeps the booked times of a leg whose train and stations are
//!   unchanged, so a timetable change after booking does not rewrite what was
//!   booked.
//! - **Once a train of the plan has live data, the journey starts, or it
//!   breaks,** every change appends the next revision ([`append_revision`])
//!   and never edits an older one. The superseded revision's legs get their
//!   `fate`, once ([`supersede`]).
//! - **A journey with no revision** (made by an older release during a
//!   rollout) is read as "revision 1 is the current plan": a change writes
//!   revision 1 first ([`ensure_booked`]).
//!
//! A change the owner makes to the whole plan before it starts (a move, a
//! replacement, a regular journey's option accepted) refreshes revision 1 and
//! leaves its mark there ([`mark_owner_planned`]): nothing plans that day for
//! them again ([`owner_planned_sql`]).
//!
//! The compensation baseline (§9.2) starts on revision 1 and moves to a
//! passenger-fault or chosen revision.

use std::collections::{HashMap, HashSet};

use chrono::{DateTime, NaiveDate, NaiveTime, Utc};
use serde::Serialize;
use sqlx::PgPool;

use crate::data::booked_call::BookedCall;
use crate::data::journey::{self, HeldCalls};
use crate::data::journey_train_records::{self, LegTrainRecord};
use crate::data::leg_visit::{self, BoardingHint, ReadCalls};
use crate::data::regular_journeys::london_date;

/// The legs of journey `$1` as a snapshot for revision `$2`: one
/// `journey_revision_legs` row per leg, in `leg_order`. The same SELECT
/// as the backfill migration (`20261023090500_journey_revisions_backfill.sql`),
/// which has no time window: a leg it, or a release before DS-1373, wrote has
/// none, whatever it was. Booked times are the
/// train's public (else working) times at the leg's stations, else the
/// pin's departure; a leg with no train yet gets none. [`book_picked_calls`]
/// then corrects those of a leg with its calls picked.
///
/// Only the legs `$3`, at the positions `$4`, when those are given
/// ([`fill_matched`]).
const SNAPSHOT_LEGS: &str = "\
INSERT INTO journey_revision_legs \
    (revision_id, position, source_leg_id, kind, train_uid, service_date, trains_id, \
     atoc_code, origin_crs, destination_crs, booked_departure, booked_arrival, \
     transit_mode, origin_place, destination_place, line_name, \
     planned_departure, planned_arrival, ticket_ids, \
     origin_stop_id, destination_stop_id, transit_network, transit_line_id, headsign, \
     depart_after, depart_before, arrive_after, arrive_before) \
SELECT $2, \
       CASE WHEN $3::BIGINT[] IS NULL THEN ROW_NUMBER() OVER (ORDER BY jl.leg_order)::INT \
            ELSE ($4::INT[])[array_position($3, jl.id)] END, \
       jl.id, jl.kind, tr.train_uid, jl.service_date, ts.trains_id, \
       (SELECT MIN(sdd.operator_atoc) FROM schedule_destination_departures sdd \
         WHERE sdd.service_date = tr.service_date AND sdd.train_uid = tr.train_uid), \
       ends.origin_crs, ends.destination_crs, \
       COALESCE( \
           (SELECT ((cp.service_date + cp.day_offset::INT) \
                    + COALESCE(cp.public_departure, cp.booked_departure)) \
                   AT TIME ZONE 'Europe/London' \
              FROM schedule_calling_points_full cp \
             WHERE cp.service_date = tr.service_date AND cp.uid = tr.train_uid \
               AND COALESCE(cp.public_departure, cp.booked_departure) IS NOT NULL \
               AND UPPER(TRIM(cp.tiploc)) IN ( \
                   SELECT UPPER(TRIM(tc.tiploc)) FROM tiploc_crs tc \
                    WHERE UPPER(tc.crs) = ends.origin_crs \
                   UNION \
                   SELECT UPPER(TRIM(sc.tiploc)) FROM stanox_crs sc \
                    WHERE UPPER(sc.crs) = ends.origin_crs) \
             ORDER BY cp.seq LIMIT 1), \
           ts.pin_scheduled_departure), \
       (SELECT ((cp.service_date + cp.day_offset::INT) \
                + COALESCE(cp.public_arrival, cp.booked_arrival)) \
               AT TIME ZONE 'Europe/London' \
          FROM schedule_calling_points_full cp \
         WHERE cp.service_date = tr.service_date AND cp.uid = tr.train_uid \
           AND COALESCE(cp.public_arrival, cp.booked_arrival) IS NOT NULL \
           AND UPPER(TRIM(cp.tiploc)) IN ( \
               SELECT UPPER(TRIM(tc.tiploc)) FROM tiploc_crs tc \
                WHERE UPPER(tc.crs) = ends.destination_crs \
               UNION \
               SELECT UPPER(TRIM(sc.tiploc)) FROM stanox_crs sc \
                WHERE UPPER(sc.crs) = ends.destination_crs) \
         ORDER BY cp.seq DESC LIMIT 1), \
       jl.transit_mode, jl.origin_place, jl.destination_place, jl.line_name, \
       jl.planned_departure, jl.planned_arrival, \
       COALESCE( \
           (SELECT array_agg(t.id ORDER BY t.id) FROM tracked_train_tickets t \
             WHERE t.tracked_train_id = jl.train_subscription_id), \
           '{}'), \
       jl.origin_stop_id, jl.destination_stop_id, jl.transit_network, jl.transit_line_id, \
       jl.headsign, jl.depart_after, jl.depart_before, jl.arrive_after, jl.arrive_before \
FROM journey_legs jl \
LEFT JOIN train_subscriptions ts ON ts.id = jl.train_subscription_id \
LEFT JOIN trains tr ON tr.id = ts.trains_id \
CROSS JOIN LATERAL ( \
    SELECT UPPER(COALESCE(jl.origin_crs, ts.pin_origin_crs, tr.origin_crs)) AS origin_crs, \
           UPPER(COALESCE(jl.destination_crs, ts.pin_destination_crs, tr.destination_crs)) \
               AS destination_crs \
) ends \
WHERE jl.journey_id = $1 AND ($3 IS NULL OR jl.id = ANY($3))";

/// Why a revision was written (`journey_revisions.reason`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Reason {
    Booked,
    Replace,
    AutoShift,
    Revert,
}

impl Reason {
    pub fn as_str(self) -> &'static str {
        match self {
            Reason::Booked => "booked",
            Reason::Replace => "replace",
            Reason::AutoShift => "auto_shift",
            Reason::Revert => "revert",
        }
    }
}

/// What a new (non-booked) revision records.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RevisionMeta {
    pub reason: Reason,
    /// `journey_breaks.cause` vocabulary, or `user_choice`; `None` for a
    /// change the plan sweep made.
    pub cause: Option<String>,
    /// `operator`, `user`, `none` or `unknown`.
    pub fault: String,
    pub break_id: Option<i64>,
    /// The revision a [`Reason::Revert`] goes back to.
    pub reverts_to: Option<i32>,
    /// Whether it moves the whole journey (`POST /Journeys/{id}/move`). To
    /// another day ([`is_another_day`]) that is its owner's change, with the
    /// fault `none`, even when a break led to it: the wait until then is no
    /// delay.
    pub moved: bool,
    /// `owner` or `system`.
    pub actor: &'static str,
}

impl RevisionMeta {
    /// A change the owner made with no break open (§4.2's `user_choice`).
    pub fn user_choice() -> Self {
        Self {
            reason: Reason::Replace,
            cause: Some("user_choice".to_string()),
            fault: "none".to_string(),
            break_id: None,
            reverts_to: None,
            moved: false,
            actor: "owner",
        }
    }

    /// The plan sweep's change to a regular journey's day: ours, not the
    /// owner's.
    pub fn sweep() -> Self {
        Self {
            reason: Reason::AutoShift,
            cause: None,
            fault: "none".to_string(),
            break_id: None,
            reverts_to: None,
            moved: false,
            actor: "system",
        }
    }

    /// Whether this revision becomes the compensation baseline (§9.2): a
    /// passenger-fault or chosen change moves it; a railway-fault one
    /// leaves it on the booked plan.
    fn moves_baseline(&self) -> bool {
        matches!(self.fault.as_str(), "user" | "none") && self.reason != Reason::Revert
    }
}

/// The latest revision of a journey: `(id, revision_no)`.
async fn latest(
    conn: &mut sqlx::PgConnection,
    journey_id: i64,
) -> anyhow::Result<Option<(i64, i32)>> {
    Ok(sqlx::query_as(
        "SELECT id, revision_no FROM journey_revisions WHERE journey_id = $1 \
         ORDER BY revision_no DESC LIMIT 1",
    )
    .bind(journey_id)
    .fetch_optional(&mut *conn)
    .await?)
}

async fn insert_revision(
    conn: &mut sqlx::PgConnection,
    journey_id: i64,
    revision_no: i32,
    meta: Option<&RevisionMeta>,
) -> anyhow::Result<i64> {
    let (reason, cause, fault, break_id, actor) = match meta {
        None => (Reason::Booked.as_str(), None, None, None, "owner"),
        Some(meta) => (
            meta.reason.as_str(),
            meta.cause.as_deref(),
            Some(meta.fault.as_str()),
            meta.break_id,
            meta.actor,
        ),
    };
    let (id,): (i64,) = sqlx::query_as(
        "INSERT INTO journey_revisions \
             (journey_id, revision_no, reason, cause, fault, break_id, actor, is_compensation_baseline) \
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8) RETURNING id",
    )
    .bind(journey_id)
    .bind(revision_no)
    .bind(reason)
    .bind(cause)
    .bind(fault)
    .bind(break_id)
    .bind(actor)
    .bind(meta.is_none())
    .fetch_one(&mut *conn)
    .await?;
    snapshot_legs(conn, journey_id, id).await?;
    Ok(id)
}

/// Revision 1 for a journey with none, from its current legs; the latest
/// revision's id either way, with the trains the versions' legs were matched to
/// since ([`fill_versions`]), so that a change about to be made keeps them. The caller
/// holds the journey row lock.
pub async fn ensure_booked(conn: &mut sqlx::PgConnection, journey_id: i64) -> anyhow::Result<i64> {
    if let Some((id, _)) = latest(conn, journey_id).await? {
        fill_versions(conn, journey_id, id).await?;
        return Ok(id);
    }
    insert_revision(conn, journey_id, 1, None).await
}

/// Gives the legs of revision `revision_id`, the latest, that have no train the
/// one their leg of the journey has by now: the notifier matches a train to a
/// time window without writing a revision. A leg with a train recorded is left
/// as it is.
async fn fill_matched(
    conn: &mut sqlx::PgConnection,
    journey_id: i64,
    revision_id: i64,
) -> anyhow::Result<()> {
    let (legs, positions): (Vec<i64>, Vec<i32>) = sqlx::query_as(
        "DELETE FROM journey_revision_legs rl USING journey_legs jl, train_subscriptions ts \
         WHERE rl.revision_id = $2 AND rl.train_uid IS NULL AND rl.fate = 'planned' \
           AND jl.id = rl.source_leg_id AND jl.journey_id = $1 \
           AND ts.id = jl.train_subscription_id AND ts.trains_id IS NOT NULL \
         RETURNING jl.id, rl.position",
    )
    .bind(journey_id)
    .bind(revision_id)
    .fetch_all(&mut *conn)
    .await?
    .into_iter()
    .unzip::<i64, i32, _, _>();
    if legs.is_empty() {
        return Ok(());
    }
    sqlx::query(SNAPSHOT_LEGS)
        .bind(journey_id)
        .bind(revision_id)
        .bind(&legs)
        .bind(&positions)
        .execute(&mut *conn)
        .await?;
    book_picked_calls(conn, revision_id, Some(&legs)).await
}

/// SQL: whether the time windows of the version legs `{a}` and `{b}` are the
/// same, as far as `{a}` has one recorded.
fn same_window_sql(a: &str, b: &str) -> String {
    let window = |leg: &str| {
        format!(
            "({leg}.depart_after, {leg}.depart_before, {leg}.arrive_after, {leg}.arrive_before)"
        )
    };
    format!(
        "(ROW{a} IS NULL OR ROW{a} IS NOT DISTINCT FROM ROW{b})",
        a = window(a),
        b = window(b)
    )
}

/// [`fill_matched`] for the latest revision, `latest_id`, and then the same for
/// the ones before it: a version saved before the notifier found its leg a train
/// gets that train too, or nothing would say later which one it was. Only when
/// the leg still has the version's date, stations and time window, and its train
/// was matched, not picked by its owner.
///
/// The late matching can also move a leg to the same train on another date (a
/// night train). The versions on the run it was moved off are moved with it. A
/// person picking another day changes the leg's own date, so theirs stay.
///
/// All or nothing: on an error only the latest one is filled, as before.
async fn fill_versions(
    conn: &mut sqlx::PgConnection,
    journey_id: i64,
    latest_id: i64,
) -> anyhow::Result<()> {
    let mut tx = sqlx::Connection::begin(&mut *conn).await?;
    match try_fill_versions(&mut tx, journey_id, latest_id).await {
        Ok(()) => Ok(tx.commit().await?),
        Err(err) => {
            tx.rollback().await?;
            tracing::warn!(error = ?err, journey_id, "could not add matched trains to earlier versions");
            fill_matched(conn, journey_id, latest_id).await
        }
    }
}

/// SQL, for `$1` a journey's id: the version legs `rl` whose own leg `jl` has
/// since been moved to `tr`, another date's run of their train `old`.
const MOVED_RUN: &str = "\
    rl.revision_id = r.id AND jl.id = rl.source_leg_id AND jl.journey_id = r.journey_id \
    AND ts.id = jl.train_subscription_id AND tr.id = ts.trains_id AND old.id = rl.trains_id \
    AND tr.id <> old.id AND UPPER(tr.train_uid) = UPPER(old.train_uid) \
    AND UPPER(rl.train_uid) = UPPER(tr.train_uid) \
    AND tr.service_date <> old.service_date AND rl.service_date = jl.service_date \
    AND rl.origin_crs IS NOT DISTINCT FROM \
        UPPER(COALESCE(jl.origin_crs, ts.pin_origin_crs, tr.origin_crs)) \
    AND rl.destination_crs IS NOT DISTINCT FROM \
        UPPER(COALESCE(jl.destination_crs, ts.pin_destination_crs, tr.destination_crs))";

async fn try_fill_versions(
    conn: &mut sqlx::PgConnection,
    journey_id: i64,
    latest_id: i64,
) -> anyhow::Result<()> {
    let (moved, positions): (Vec<i64>, Vec<i32>) = sqlx::query_as(&format!(
        "UPDATE journey_revision_legs rl \
         SET train_uid = NULL, trains_id = NULL, booked_departure = NULL, booked_arrival = NULL \
         FROM journey_revisions r, journey_legs jl, train_subscriptions ts, trains tr, trains old \
         WHERE r.journey_id = $1 AND {MOVED_RUN} \
         RETURNING rl.revision_id, rl.position"
    ))
    .bind(journey_id)
    .fetch_all(&mut *conn)
    .await?
    .into_iter()
    .unzip::<i64, i32, _, _>();
    fill_matched(conn, journey_id, latest_id).await?;
    sqlx::query(&format!(
        "UPDATE journey_revision_legs rl \
         SET train_uid = n.train_uid, trains_id = n.trains_id, atoc_code = n.atoc_code, \
             booked_departure = n.booked_departure, booked_arrival = n.booked_arrival \
         FROM journey_revisions r, journey_revision_legs n, journey_legs jl \
         WHERE r.journey_id = $1 AND rl.revision_id = r.id AND r.id <> $2 \
           AND n.revision_id = $2 AND n.source_leg_id = rl.source_leg_id \
           AND jl.id = rl.source_leg_id AND rl.kind = 'train' AND rl.train_uid IS NULL \
           AND n.train_uid IS NOT NULL AND n.trains_id IS NOT NULL \
           AND rl.service_date = n.service_date \
           AND rl.origin_crs IS NOT DISTINCT FROM n.origin_crs \
           AND rl.destination_crs IS NOT DISTINCT FROM n.destination_crs \
           AND (jl.match_mode = 'auto' AND {} \
                OR EXISTS (SELECT 1 FROM UNNEST($3::BIGINT[], $4::INT[]) AS m(revision_id, position) \
                            WHERE m.revision_id = rl.revision_id AND m.position = rl.position))",
        same_window_sql("rl", "n")
    ))
    .bind(journey_id)
    .bind(latest_id)
    .bind(&moved)
    .bind(&positions)
    .execute(&mut *conn)
    .await?;
    if !moved.is_empty() {
        // What was written of the run no version is on any more.
        sqlx::query(
            "DELETE FROM journey_train_records rec WHERE rec.journey_id = $1 \
               AND NOT EXISTS (SELECT 1 FROM journey_revisions r \
                               JOIN journey_revision_legs l ON l.revision_id = r.id \
                               WHERE r.journey_id = $1 AND l.trains_id = rec.trains_id)",
        )
        .bind(journey_id)
        .execute(&mut *conn)
        .await?;
    }
    Ok(())
}

/// [`fill_versions`] for every journey with an earlier version that a match has
/// changed something for. The hourly pass: while the leg is still the journey's,
/// it holds its train itself, and a change fills the versions first.
pub(crate) async fn fill_matched_versions(pool: &PgPool) -> anyhow::Result<()> {
    let journeys: Vec<i64> = sqlx::query_scalar(&format!(
        "SELECT r.journey_id FROM journey_revisions r, journey_revision_legs rl, \
                journey_legs jl, train_subscriptions ts, trains tr \
         WHERE rl.revision_id = r.id AND rl.kind = 'train' AND rl.train_uid IS NULL \
           AND jl.id = rl.source_leg_id AND jl.journey_id = r.journey_id \
           AND ts.id = jl.train_subscription_id AND tr.id = ts.trains_id \
           AND jl.match_mode = 'auto' AND rl.service_date = jl.service_date \
           AND {earlier} \
         UNION \
         SELECT r.journey_id FROM journey_revisions r, journey_revision_legs rl, \
                journey_legs jl, train_subscriptions ts, trains tr, trains old \
         WHERE {MOVED_RUN} AND {earlier}",
        earlier = has_earlier_plan_sql("r.journey_id")
    ))
    .fetch_all(pool)
    .await?;
    for journey_id in journeys {
        let mut tx = pool.begin().await?;
        let held: Option<i64> =
            sqlx::query_scalar("SELECT id FROM journeys WHERE id = $1 FOR UPDATE SKIP LOCKED")
                .bind(journey_id)
                .fetch_optional(&mut *tx)
                .await?;
        // Being changed now, which fills them too, or deleted.
        if held.is_none() {
            continue;
        }
        if let Some((latest_id, _)) = latest(&mut tx, journey_id).await? {
            fill_versions(&mut tx, journey_id, latest_id).await?;
        }
        tx.commit().await?;
    }
    Ok(())
}

/// Writes revision `revision_id`'s legs from the journey's current ones.
async fn snapshot_legs(
    conn: &mut sqlx::PgConnection,
    journey_id: i64,
    revision_id: i64,
) -> anyhow::Result<()> {
    sqlx::query(SNAPSHOT_LEGS)
        .bind(journey_id)
        .bind(revision_id)
        .bind(None::<&[i64]>)
        .bind(None::<&[i32]>)
        .execute(&mut *conn)
        .await?;
    book_picked_calls(conn, revision_id, None).await
}

/// A leg with its calls picked (`data::booked_call`), as `data::leg_visit`
/// reads it. `origin` and `destination` are the revision's.
#[derive(sqlx::FromRow)]
struct PickedLeg {
    source_leg_id: i64,
    trains_id: i64,
    origin: String,
    destination: String,
    service_date: NaiveDate,
    depart_after: Option<NaiveTime>,
    depart_before: Option<NaiveTime>,
    booked_departure: Option<DateTime<Utc>>,
    booked_arrival: Option<DateTime<Utc>>,
    pin_departure: Option<DateTime<Utc>>,
    /// What the revision has booked.
    plan_departure: Option<DateTime<Utc>>,
    plan_arrival: Option<DateTime<Utc>>,
}

impl PickedLeg {
    fn picked(&self) -> BookedCall {
        BookedCall {
            departure: self.booked_departure,
            arrival: self.booked_arrival,
        }
    }

    /// The calls the leg boards and ends at when `picked` are the times stored
    /// on it, as every page reads them. `None` for a train that calls once at
    /// each station, or whose calls are not held.
    fn calls(&self, held: &HeldCalls, picked: BookedCall) -> Option<ReadCalls> {
        leg_visit::read_calls(
            held,
            &self.origin,
            &self.destination,
            BoardingHint {
                service_date: Some(self.service_date),
                depart_after: self.depart_after,
                depart_before: self.depart_before,
                pin_departure: self.pin_departure,
                booked: picked,
                ..BoardingHint::default()
            },
        )
    }
}

/// The train legs of revision `revision_id` that are still the journey's, or
/// those of them in `only`.
async fn picked_legs(
    conn: &mut sqlx::PgConnection,
    revision_id: i64,
    only: Option<&[i64]>,
) -> anyhow::Result<Vec<PickedLeg>> {
    Ok(sqlx::query_as(
        "SELECT rl.source_leg_id, ts.trains_id, rl.origin_crs AS origin, \
                rl.destination_crs AS destination, jl.service_date, jl.depart_after, \
                jl.depart_before, jl.booked_departure, jl.booked_arrival, \
                CASE WHEN UPPER(TRIM(ts.pin_origin_crs)) = rl.origin_crs \
                     THEN ts.pin_scheduled_departure END AS pin_departure, \
                rl.booked_departure AS plan_departure, rl.booked_arrival AS plan_arrival \
         FROM journey_revision_legs rl \
         JOIN journey_legs jl ON jl.id = rl.source_leg_id \
         JOIN train_subscriptions ts ON ts.id = jl.train_subscription_id \
         WHERE rl.revision_id = $1 AND ts.trains_id IS NOT NULL \
           AND ($2::BIGINT[] IS NULL OR jl.id = ANY($2)) \
           AND rl.origin_crs IS NOT NULL AND rl.destination_crs IS NOT NULL",
    )
    .bind(revision_id)
    .bind(only)
    .fetch_all(&mut *conn)
    .await?)
}

/// Books each leg of revision `revision_id` (or of those in `only`) that has its calls picked at the
/// times those calls have now. Only where the times stored still name calls of
/// the train: else the snapshot's own rule stands. A train that calls once at
/// each station is booked here too: the snapshot reads each time in the hour
/// that repeats when the clocks go back by itself, so it can put the arrival
/// before the departure.
async fn book_picked_calls(
    conn: &mut sqlx::PgConnection,
    revision_id: i64,
    only: Option<&[i64]>,
) -> anyhow::Result<()> {
    for leg in picked_legs(conn, revision_id, only).await? {
        if leg.picked().is_empty() {
            continue;
        }
        let held = journey::held_calls(conn, leg.trains_id).await?;
        let times = match leg.calls(&held, leg.picked()) {
            Some(calls) => calls.picked.then_some(calls.times),
            None => leg_visit::only_calls(&held.stops, &leg.origin, &leg.destination, leg.picked()),
        };
        let Some(times) = times else {
            continue;
        };
        sqlx::query(
            "UPDATE journey_revision_legs \
             SET booked_departure = COALESCE($3, booked_departure), \
                 booked_arrival = COALESCE($4, booked_arrival) \
             WHERE revision_id = $1 AND source_leg_id = $2",
        )
        .bind(revision_id)
        .bind(leg.source_leg_id)
        .bind(times.departure)
        .bind(times.arrival)
        .execute(&mut *conn)
        .await?;
    }
    Ok(())
}

/// Rewrites revision `revision_id`'s legs from the journey's current legs,
/// keeping the booked times of every leg whose train, date and stations
/// are unchanged (or, for an untracked leg, whose planned times are). Not
/// those of a leg whose calls were picked just now: `repick`, or a new leg in
/// the place of one on the same train.
async fn refresh(
    conn: &mut sqlx::PgConnection,
    journey_id: i64,
    revision_id: i64,
    repick: Option<Repick>,
) -> anyhow::Result<()> {
    type Kept = (
        Option<i64>,
        Option<String>,
        NaiveDate,
        Option<String>,
        Option<String>,
        Option<DateTime<Utc>>,
        Option<DateTime<Utc>>,
    );
    let kept: Vec<Kept> = sqlx::query_as(
        "SELECT source_leg_id, train_uid, service_date, origin_crs, destination_crs, \
                booked_departure, booked_arrival \
         FROM journey_revision_legs WHERE revision_id = $1 AND train_uid IS NOT NULL",
    )
    .bind(revision_id)
    .fetch_all(&mut *conn)
    .await?;
    sqlx::query("DELETE FROM journey_revision_legs WHERE revision_id = $1")
        .bind(revision_id)
        .execute(&mut *conn)
        .await?;
    snapshot_legs(conn, journey_id, revision_id).await?;
    for (leg_id, uid, date, origin, destination, departure, arrival) in kept {
        if departure.is_none() && arrival.is_none() {
            continue;
        }
        sqlx::query(
            "UPDATE journey_revision_legs rl \
             SET booked_departure = COALESCE($6, rl.booked_departure), \
                 booked_arrival = COALESCE($7, rl.booked_arrival) \
             WHERE rl.revision_id = $1 AND rl.train_uid = $2 AND rl.service_date = $3 \
               AND rl.origin_crs IS NOT DISTINCT FROM $4 \
               AND rl.destination_crs IS NOT DISTINCT FROM $5 \
               AND rl.source_leg_id IS DISTINCT FROM $8 \
               AND (rl.source_leg_id = $9 OR NOT EXISTS ( \
                       SELECT 1 FROM journey_legs jl WHERE jl.id = rl.source_leg_id \
                          AND COALESCE(jl.booked_departure, jl.booked_arrival) IS NOT NULL))",
        )
        .bind(revision_id)
        .bind(uid)
        .bind(date)
        .bind(origin)
        .bind(destination)
        .bind(departure)
        .bind(arrival)
        .bind(repick.map(|repick| repick.leg_id))
        .bind(leg_id)
        .execute(&mut *conn)
        .await?;
    }
    Ok(())
}

/// SQL: whether a leg of the plan the journey with the id `{journey_id}` had
/// at the time has left by `{now}`, by its booked or planned departure. A leg
/// whose plan was replaced before it left doesn't count, except once the day
/// has had a break or a missed train: that journey is under way by the plan
/// that broke, for as long as it is still on that plan's date.
pub(crate) fn leg_left_sql(journey_id: &str, now: &str) -> String {
    format!(
        "EXISTS (SELECT 1 FROM journey_revisions ll_r \
                 JOIN journey_revision_legs ll_l ON ll_l.revision_id = ll_r.id \
                 WHERE ll_r.journey_id = {journey_id} \
                   AND COALESCE(ll_l.booked_departure, ll_l.planned_departure) <= {now} \
                   AND NOT EXISTS (SELECT 1 FROM journey_revisions ll_n \
                                   WHERE ll_n.journey_id = ll_r.journey_id \
                                     AND ll_n.revision_no > ll_r.revision_no \
                                     AND ll_n.created_at \
                                         < COALESCE(ll_l.booked_departure, ll_l.planned_departure) \
                                     AND NOT ({broke} \
                                         AND (SELECT MIN(ll_d.service_date) \
                                              FROM journey_revision_legs ll_d \
                                              WHERE ll_d.revision_id = ll_r.id) \
                                             = (SELECT MIN(ll_j.service_date) \
                                                FROM journey_legs ll_j \
                                                WHERE ll_j.journey_id = {journey_id}))))",
        broke = has_broken_sql(journey_id),
    )
}

/// SQL: whether the journey with the id `{journey_id}` has had a break or a
/// missed train.
fn has_broken_sql(journey_id: &str) -> String {
    format!(
        "(EXISTS (SELECT 1 FROM journey_breaks hb_b WHERE hb_b.journey_id = {journey_id}) \
          OR EXISTS (SELECT 1 FROM journey_revisions hb_r \
                     WHERE hb_r.journey_id = {journey_id} AND NOT {}))",
        chosen_sql("hb_r")
    )
}

/// SQL: whether the journey with the id `{journey_id}` has a break or an
/// earlier plan, which deleting it would lose.
pub(crate) fn has_history_sql(journey_id: &str) -> String {
    format!(
        "(EXISTS (SELECT 1 FROM journey_breaks hh_b WHERE hh_b.journey_id = {journey_id}) OR {})",
        has_earlier_plan_sql(journey_id)
    )
}

/// SQL: whether the journey with the id `{journey_id}` has an earlier plan.
pub(crate) fn has_earlier_plan_sql(journey_id: &str) -> String {
    format!(
        "EXISTS (SELECT 1 FROM journey_revisions hh_r \
                 WHERE hh_r.journey_id = {journey_id} AND hh_r.revision_no > 1)"
    )
}

/// SQL: whether revision `{revision}` (an alias of `journey_revisions`) is the
/// booked plan or a later one made while planning: one its owner chose or the
/// plan sweep made. A break or a missed train makes the others.
pub(crate) fn chosen_sql(revision: &str) -> String {
    format!(
        "({revision}.revision_no = 1 OR COALESCE({revision}.cause, 'user_choice') = 'user_choice')"
    )
}

/// SQL: the number of the last revision the journey with the id `{journey_id}`
/// got while it was still being planned ([`still_planning`]): the booked plan,
/// or a later one chosen before any leg of the plan before it left and before
/// any break.
pub(crate) fn last_planned_sql(journey_id: &str) -> String {
    format!(
        "(SELECT COALESCE(MIN(lp_n.revision_no) - 1, \
                          (SELECT MAX(revision_no) FROM journey_revisions \
                            WHERE journey_id = {journey_id})) \
          FROM journey_revisions lp_n \
          JOIN journey_revisions lp_p ON lp_p.journey_id = lp_n.journey_id \
                                     AND lp_p.revision_no = lp_n.revision_no - 1 \
          WHERE lp_n.journey_id = {journey_id} \
            AND (NOT {} \
                 OR EXISTS (SELECT 1 FROM journey_breaks lp_b \
                             WHERE lp_b.journey_id = lp_n.journey_id \
                               AND lp_b.detected_at <= lp_n.created_at) \
                 OR EXISTS (SELECT 1 FROM journey_revision_legs lp_l \
                             WHERE lp_l.revision_id = lp_p.id \
                               AND (COALESCE(lp_l.booked_departure, lp_l.planned_departure) \
                                        <= lp_n.created_at \
                                    OR lp_l.service_date \
                                        < (lp_n.created_at AT TIME ZONE 'Europe/London')::date))))",
        chosen_sql("lp_n")
    )
}

/// Whether a journey's plan is still being planned (§4.3): it has never
/// broken, its owner missed no train, and no leg has left. Its later
/// revisions, if any, are then changes made once a train had live data
/// ([`chosen_sql`]). Left means a booked or planned departure at or before
/// `now` ([`leg_left_sql`]), or a leg dated before today in London.
pub async fn still_planning(
    conn: &mut sqlx::PgConnection,
    journey_id: i64,
    now: DateTime<Utc>,
) -> anyhow::Result<bool> {
    let (planning,): (bool,) = sqlx::query_as(&format!(
        "SELECT NOT {} \
            AND NOT {} \
            AND NOT EXISTS (SELECT 1 FROM journey_legs \
                             WHERE journey_id = $1 \
                               AND (service_date < ($2 AT TIME ZONE 'Europe/London')::date \
                                    OR planned_departure <= $2))",
        has_broken_sql("$1"),
        leg_left_sql("$1", "$2")
    ))
    .bind(journey_id)
    .bind(now)
    .fetch_one(&mut *conn)
    .await?;
    Ok(planning)
}

/// Whether there is live data for any train of revision `revision_id`: from
/// then on a change keeps that plan, as what happened to its trains may matter
/// for a claim. Any of these counts, and a doubtful one does too:
///
/// - TRUST has reported it (activated, moved or cancelled), or gave a reason
///   for its cancellation, even days ahead;
/// - Darwin has sent a status (a forecast, an actual time or a platform) for
///   one of its calls, or has cancelled or deleted the train or a call. Its
///   schedule alone, which comes ahead of the day, doesn't count, nor does a
///   change in the timetable;
/// - a station board was read for one of its stops.
///
/// By the train's UID and date, each an index lookup, so a train nobody tracks
/// any more is found too, and by the train the leg was bound to: a night train
/// tracked just after midnight can have a leg dated the day after it. A leg with
/// no train (a time window, a Tube ride) has no live data.
pub async fn has_live_data(
    conn: &mut sqlx::PgConnection,
    revision_id: i64,
) -> anyhow::Result<bool> {
    Ok(sqlx::query_scalar(
        "SELECT EXISTS ( \
             SELECT 1 FROM ( \
                 SELECT l.train_uid, l.service_date FROM journey_revision_legs l \
                  WHERE l.revision_id = $1 AND l.train_uid IS NOT NULL \
                 UNION \
                 SELECT tr.train_uid, tr.service_date FROM journey_revision_legs l \
                   JOIN trains tr ON tr.id = l.trains_id WHERE l.revision_id = $1) k \
             WHERE EXISTS (SELECT 1 FROM trains tr \
                            WHERE tr.train_uid = k.train_uid \
                              AND tr.service_date = k.service_date \
                              AND (EXISTS (SELECT 1 FROM train_movement_events e \
                                            WHERE e.trains_id = tr.id) \
                                   OR EXISTS (SELECT 1 FROM train_reasons c \
                                               WHERE c.trains_id = tr.id) \
                                   OR EXISTS (SELECT 1 FROM train_current_state cs \
                                               WHERE cs.trains_id = tr.id \
                                                 AND cs.status <> 'awaiting_activation'))) \
                OR EXISTS (SELECT 1 FROM darwin_services s \
                            WHERE s.uid = k.train_uid AND s.ssd = k.service_date \
                              AND (s.is_deleted OR s.cancel_reason IS NOT NULL \
                                   OR EXISTS (SELECT 1 FROM darwin_calls c \
                                               WHERE c.rid = s.rid \
                                                 AND (c.ts_ts IS NOT NULL OR c.is_cancelled)))) \
                OR EXISTS (SELECT 1 FROM tracked_stop_boards b \
                            WHERE b.train_uid = k.train_uid \
                              AND b.service_date = k.service_date) \
                OR EXISTS (SELECT 1 FROM tracked_stop_arrival_boards b \
                            WHERE b.train_uid = k.train_uid \
                              AND b.service_date = k.service_date))",
    )
    .bind(revision_id)
    .fetch_one(&mut *conn)
    .await?)
}

/// Whether a change its owner makes to a journey now rewrites its booked plan
/// in place, rather than keeping it and adding a revision: revision 1 is its
/// only one, it is [`still_planning`], and no train of it [`has_live_data`].
/// The caller holds the journey row lock and has called [`ensure_booked`].
pub async fn rewrites_booked(
    conn: &mut sqlx::PgConnection,
    journey_id: i64,
    now: DateTime<Utc>,
) -> anyhow::Result<bool> {
    let Some((id, 1)) = latest(conn, journey_id).await? else {
        return Ok(false);
    };
    if !still_planning(conn, journey_id, now).await? {
        return Ok(false);
    }
    // In a savepoint: when it can't be told, the plan is kept. One too many is
    // harmless, one too few is not.
    let mut check = sqlx::Connection::begin(&mut *conn).await?;
    let live = has_live_data(&mut check, id).await;
    check.rollback().await?;
    Ok(!live.unwrap_or_else(|err| {
        tracing::warn!(error = ?err, journey_id, "could not look for live data; keeping the plan");
        true
    }))
}

/// A leg of a plan as compared for "did anything change": what it is, and the
/// time window of a train leg that has no train yet, if any is recorded.
type LegSignature = (String, Option<String>);

/// Whether the plan is still `stored`. A version from before its window was
/// kept has none, which is no change by itself.
fn same_plan(stored: &[LegSignature], current: &[LegSignature]) -> bool {
    stored.len() == current.len()
        && stored
            .iter()
            .zip(current)
            .all(|(was, is)| was.0 == is.0 && (was.1.is_none() || was.1 == is.1))
}

/// SQL: the window half of a [`LegSignature`], for the leg `{leg}` with the
/// train `{uid}`.
fn window_signature_sql(leg: &str, uid: &str) -> String {
    format!(
        "CASE WHEN {uid} IS NULL AND {leg}.kind = 'train' \
                   AND COALESCE({leg}.depart_after, {leg}.depart_before, \
                                {leg}.arrive_after, {leg}.arrive_before) IS NOT NULL \
              THEN jsonb_build_array({leg}.depart_after, {leg}.depart_before, \
                                     {leg}.arrive_after, {leg}.arrive_before)::text END"
    )
}

async fn plan_signature(
    conn: &mut sqlx::PgConnection,
    revision_id: i64,
) -> anyhow::Result<Vec<LegSignature>> {
    Ok(sqlx::query_as(&format!(
        "SELECT concat_ws('|', source_leg_id, kind, train_uid, service_date, origin_crs, \
                          destination_crs, transit_mode, origin_place, destination_place, \
                          planned_departure, planned_arrival), {} \
         FROM journey_revision_legs l WHERE revision_id = $1 ORDER BY position",
        window_signature_sql("l", "l.train_uid")
    ))
    .bind(revision_id)
    .fetch_all(&mut *conn)
    .await?)
}

/// A leg whose train was picked again in this save with other times for its
/// calls than were stored (`data::booked_call`). The times alone can't tell
/// this from a retiming, so the pick itself says so.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Repick {
    pub leg_id: i64,
    /// The times stored before the pick.
    pub before: BookedCall,
}

/// Whether `repick` moved its leg to another of the same train's calls than
/// revision `revision_id` has it on. The signatures leave the times out, since
/// a leg with no call picked has none. Both picks are read against the calls
/// the train has now, so picking the same call again after a retiming is no
/// change. A leg with nothing picked before was on the calls its plan booked.
async fn another_call_picked(
    conn: &mut sqlx::PgConnection,
    revision_id: i64,
    repick: Repick,
) -> anyhow::Result<bool> {
    let legs = picked_legs(conn, revision_id, Some(&[repick.leg_id])).await?;
    let Some(leg) = legs.first() else {
        return Ok(false);
    };
    let held = journey::held_calls(conn, leg.trains_id).await?;
    let Some(now) = leg.calls(&held, leg.picked()) else {
        return Ok(false);
    };
    let before = if repick.before.is_empty() {
        BookedCall {
            departure: leg.plan_departure,
            arrival: leg.plan_arrival,
        }
    } else {
        repick.before
    };
    Ok(leg.calls(&held, before).map(|calls| calls.choice) != Some(now.choice))
}

async fn current_signature(
    conn: &mut sqlx::PgConnection,
    journey_id: i64,
) -> anyhow::Result<Vec<LegSignature>> {
    Ok(sqlx::query_as(&format!(
        "SELECT concat_ws('|', jl.id, jl.kind, tr.train_uid, jl.service_date, \
                          UPPER(COALESCE(jl.origin_crs, ts.pin_origin_crs, tr.origin_crs)), \
                          UPPER(COALESCE(jl.destination_crs, ts.pin_destination_crs, tr.destination_crs)), \
                          jl.transit_mode, jl.origin_place, jl.destination_place, \
                          jl.planned_departure, jl.planned_arrival), {} \
         FROM journey_legs jl \
         LEFT JOIN train_subscriptions ts ON ts.id = jl.train_subscription_id \
         LEFT JOIN trains tr ON tr.id = ts.trains_id \
         WHERE jl.journey_id = $1 ORDER BY jl.leg_order",
        window_signature_sql("jl", "tr.train_uid")
    ))
    .bind(journey_id)
    .fetch_all(&mut *conn)
    .await?)
}

/// Appends the next revision, a snapshot of the journey's current legs,
/// and sets the superseded revision's fates ([`supersede`]). The trains of
/// every version are then followed to their end
/// (`data::journey_train_records`). The caller
/// holds the journey row lock and has already changed `journey_legs`.
/// `break_position` is the 1-based position, in the superseded revision,
/// of the first leg that no longer works (the trigger), and `trigger_fate`
/// what happened to it; `None` for a change with no break.
pub async fn append_revision(
    conn: &mut sqlx::PgConnection,
    journey_id: i64,
    meta: &RevisionMeta,
    trigger: Option<(i32, &str)>,
    now: DateTime<Utc>,
) -> anyhow::Result<i64> {
    let previous = latest(conn, journey_id).await?;
    let next_no = previous.map_or(1, |(_, no)| no + 1);
    let id = insert_revision(conn, journey_id, next_no, Some(meta)).await?;
    if let Some((previous_id, _)) = previous {
        supersede(conn, previous_id, id, trigger, now).await?;
    }
    let another_day = match previous {
        Some((previous_id, _)) if meta.moved => moves_to_another_day(conn, previous_id, id).await?,
        _ => false,
    };
    if another_day {
        sqlx::query("UPDATE journey_revisions SET fault = 'none' WHERE id = $1")
            .bind(id)
            .execute(&mut *conn)
            .await?;
    }
    let baseline = if another_day || meta.moves_baseline() {
        Some(id)
    } else if let Some(target) = meta.reverts_to {
        baseline_of_revert(conn, journey_id, target, id).await?
    } else {
        None
    };
    if let Some(baseline) = baseline {
        sqlx::query(
            "UPDATE journey_revisions SET is_compensation_baseline = (id = $2) \
             WHERE journey_id = $1 AND is_compensation_baseline <> (id = $2)",
        )
        .bind(journey_id)
        .bind(baseline)
        .execute(&mut *conn)
        .await?;
    }
    journey_train_records::follow(conn, journey_id).await?;
    Ok(id)
}

/// How far from the plan before a moved journey has to set off, earlier or
/// later, to be travelled on another day ([`is_another_day`]).
const ANOTHER_DAY_APART: chrono::Duration = chrono::Duration::hours(4);

/// Whether a move from a plan that sets off at `before` to one at `after` is to
/// another day, not to another train of the same trip: on another date in London
/// and more than [`ANOTHER_DAY_APART`] earlier or later. So the 00:10 taken for
/// a cancelled 23:50 is late, and the next morning's train isn't. Nor is a train
/// the day before early. Not when a time is unknown.
fn is_another_day(before: Option<DateTime<Utc>>, after: Option<DateTime<Utc>>) -> bool {
    before.zip(after).is_some_and(|(before, after)| {
        london_date(before) != london_date(after) && (after - before).abs() > ANOTHER_DAY_APART
    })
}

/// [`is_another_day`] for the first departures of revisions `before` and
/// `after`. By the clock, as a night train's leg can be dated by its train or
/// by the day it leaves.
async fn moves_to_another_day(
    conn: &mut sqlx::PgConnection,
    before: i64,
    after: i64,
) -> anyhow::Result<bool> {
    let (before, after) = sqlx::query_as(
        "SELECT MIN(COALESCE(booked_departure, planned_departure)) FILTER (WHERE revision_id = $1), \
                MIN(COALESCE(booked_departure, planned_departure)) FILTER (WHERE revision_id = $2) \
         FROM journey_revision_legs WHERE revision_id IN ($1, $2)",
    )
    .bind(before)
    .bind(after)
    .fetch_one(&mut *conn)
    .await?;
    Ok(is_another_day(before, after))
}

/// The compensation baseline after going back to revision `target`, written as
/// revision `id`: `None` to leave it where it is, when it was already set by
/// then, so that undoing a change the railway caused keeps it. Otherwise a
/// change since then moved it, and it goes back too: to the new revision, whose
/// plan is `target`'s, or to an earlier one that `target` was measured against
/// ([`baselines`]).
async fn baseline_of_revert(
    conn: &mut sqlx::PgConnection,
    journey_id: i64,
    target: i32,
    id: i64,
) -> anyhow::Result<Option<i64>> {
    let moved: bool = sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM journey_revisions \
                        WHERE journey_id = $1 AND is_compensation_baseline AND revision_no > $2)",
    )
    .bind(journey_id)
    .bind(target)
    .fetch_one(&mut *conn)
    .await?;
    if !moved {
        return Ok(None);
    }
    let (ids, plans): (Vec<i64>, Vec<PastPlan>) =
        sqlx::query_as::<_, (i64, String, Option<String>, Vec<String>)>(
            "SELECT r.id, r.reason, r.fault, \
                    ARRAY(SELECT jsonb_build_array(l.kind, l.train_uid, l.service_date, \
                                     UPPER(l.origin_crs), UPPER(l.destination_crs), \
                                     l.transit_mode, l.origin_place, l.destination_place, \
                                     l.planned_departure, l.planned_arrival)::text \
                          FROM journey_revision_legs l WHERE l.revision_id = r.id \
                          ORDER BY l.position) \
             FROM journey_revisions r WHERE r.journey_id = $1 AND r.revision_no <= $2 \
             ORDER BY r.revision_no",
        )
        .bind(journey_id)
        .bind(target)
        .fetch_all(&mut *conn)
        .await?
        .into_iter()
        .map(|(id, reason, fault, legs)| {
            let change = match fault.as_deref() {
                _ if reason == Reason::Revert.as_str() => Change::Back,
                None | Some("user" | "none") => Change::Theirs,
                Some(_) => Change::Railways,
            };
            (id, PastPlan { change, legs })
        })
        .unzip();
    let Some(&against) = baselines(&plans).last() else {
        return Ok(Some(id));
    };
    Ok(Some(if against + 1 == ids.len() {
        id
    } else {
        ids[against]
    }))
}

/// What a plan came from, as far as the compensation baseline goes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Change {
    /// The booked plan, or a change that moves the baseline
    /// ([`RevisionMeta::moves_baseline`]).
    Theirs,
    /// A change that leaves the baseline where it is.
    Railways,
    /// Going back to an earlier plan.
    Back,
}

/// A stored plan, for [`baselines`].
#[derive(Debug, Clone, PartialEq, Eq)]
struct PastPlan {
    change: Change,
    /// What it travels on, leg by leg.
    legs: Vec<String>,
}

/// For each of `plans`, a journey's from the first on, the index of the plan it
/// is measured against. A plan made by going back is measured as the plan it
/// restored was. Which one that is isn't stored: it is the last before it with
/// the same legs. With none, it is a plan of its own.
fn baselines(plans: &[PastPlan]) -> Vec<usize> {
    let mut against: Vec<usize> = Vec::with_capacity(plans.len());
    let mut last_with: HashMap<&[String], usize> = HashMap::new();
    for (index, plan) in plans.iter().enumerate() {
        let restored = last_with.insert(&plan.legs, index);
        let own = match plan.change {
            Change::Theirs => index,
            Change::Railways => against.last().copied().unwrap_or(index),
            Change::Back => restored
                .filter(|&restored| against[restored] != restored)
                .map_or(index, |restored| against[restored]),
        };
        against.push(own);
    }
    against
}

/// Sets the fates of `previous`'s legs, once, from `planned`: a leg the
/// new plan `next` keeps (same `source_leg_id`) before the trigger is
/// `travelled` once its booked arrival has passed; the trigger leg gets
/// `trigger_fate`; a kept leg after it stays `planned` (it lives on in the
/// next revision); every other leg is `not_used`.
async fn supersede(
    conn: &mut sqlx::PgConnection,
    previous: i64,
    next: i64,
    trigger: Option<(i32, &str)>,
    now: DateTime<Utc>,
) -> anyhow::Result<()> {
    let (trigger_position, trigger_fate) = trigger.unwrap_or((i32::MAX, "not_used"));
    sqlx::query(
        "UPDATE journey_revision_legs p SET fate = CASE \
             WHEN p.position = $3 THEN $4 \
             WHEN p.source_leg_id IN (SELECT source_leg_id FROM journey_revision_legs n \
                                       WHERE n.revision_id = $2 AND n.source_leg_id IS NOT NULL) \
                  THEN CASE WHEN p.position < $3 \
                             AND COALESCE(p.booked_arrival, p.planned_arrival) <= $5 \
                            THEN 'travelled' ELSE 'planned' END \
             ELSE 'not_used' END \
         WHERE p.revision_id = $1 AND p.fate = 'planned'",
    )
    .bind(previous)
    .bind(next)
    .bind(trigger_position)
    .bind(trigger_fate)
    .bind(now)
    .execute(&mut *conn)
    .await?;
    Ok(())
}

/// The hook every journey-creating and planning-edit path calls on its own
/// transaction after changing `journey_legs` (§4.3), with the journey row
/// locked (it takes the lock itself if not):
///
/// - no revision yet: writes revision 1, the booked plan. An edit calls
///   [`ensure_booked`] before it changes a leg, so that this is only for a
///   new journey and never the plan after the edit;
/// - planned in advance ([`rewrites_booked`]): refreshes revision 1;
/// - otherwise: appends a `user_choice` revision, unless the plan is
///   unchanged since the latest one.
///
/// A deleted journey has nothing to record.
pub async fn record_plan_change(
    conn: &mut sqlx::PgConnection,
    journey_id: i64,
    now: DateTime<Utc>,
) -> anyhow::Result<()> {
    record_train_pick(conn, journey_id, None, now).await
}

/// [`record_plan_change`] after a leg's train was picked. `repick` when that
/// changed the times stored for its calls.
pub async fn record_train_pick(
    conn: &mut sqlx::PgConnection,
    journey_id: i64,
    repick: Option<Repick>,
    now: DateTime<Utc>,
) -> anyhow::Result<()> {
    record(conn, journey_id, repick, &RevisionMeta::user_choice(), now).await
}

/// [`record_plan_change`] for a change the plan sweep made.
pub async fn record_sweep_change(
    conn: &mut sqlx::PgConnection,
    journey_id: i64,
    now: DateTime<Utc>,
) -> anyhow::Result<()> {
    record(conn, journey_id, None, &RevisionMeta::sweep(), now).await
}

async fn record(
    conn: &mut sqlx::PgConnection,
    journey_id: i64,
    repick: Option<Repick>,
    meta: &RevisionMeta,
    now: DateTime<Utc>,
) -> anyhow::Result<()> {
    let exists: Option<(i64,)> = sqlx::query_as("SELECT id FROM journeys WHERE id = $1 FOR UPDATE")
        .bind(journey_id)
        .fetch_optional(&mut *conn)
        .await?;
    if exists.is_none() {
        return Ok(());
    }
    let Some((latest_id, _)) = latest(conn, journey_id).await? else {
        insert_revision(conn, journey_id, 1, None).await?;
        return Ok(());
    };
    if rewrites_booked(conn, journey_id, now).await? {
        return refresh(conn, journey_id, latest_id, repick).await;
    }
    let stored = plan_signature(conn, latest_id).await?;
    if same_plan(&stored, &current_signature(conn, journey_id).await?)
        && match repick {
            Some(repick) => !another_call_picked(conn, latest_id, repick).await?,
            None => true,
        }
    {
        return Ok(());
    }
    append_revision(conn, journey_id, meta, None, now).await?;
    Ok(())
}

/// Refreshes revision 1 from the journey's legs, when it is the only one: for
/// a caller that already knows the change is made in place
/// ([`rewrites_booked`]).
pub async fn refresh_booked(conn: &mut sqlx::PgConnection, journey_id: i64) -> anyhow::Result<()> {
    if let Some((id, 1)) = latest(conn, journey_id).await? {
        refresh(conn, journey_id, id, None).await?;
    }
    Ok(())
}

/// Before a replacement (§4.4): revision 1 written if missing, and while
/// it is the only revision, refreshed from the legs as they are now, keeping
/// booked times. With later ones, each only gets the trains it lacks
/// ([`fill_versions`]).
/// Returns the latest revision's id and number.
pub async fn prepare_replacement(
    conn: &mut sqlx::PgConnection,
    journey_id: i64,
) -> anyhow::Result<(i64, i32)> {
    match latest(conn, journey_id).await? {
        None => {
            let id = insert_revision(conn, journey_id, 1, None).await?;
            Ok((id, 1))
        }
        Some((id, 1)) => {
            refresh(conn, journey_id, id, None).await?;
            Ok((id, 1))
        }
        Some((id, no)) => {
            fill_versions(conn, journey_id, id).await?;
            Ok((id, no))
        }
    }
}

/// Records on revision 1 that the owner chose the journey's plan, which may
/// have no train to show it: the `user_choice` of a later revision, on the
/// booked one. It isn't served ([`list_revisions`]), as the booked plan has no
/// cause. The caller holds the journey row lock.
pub async fn mark_owner_planned(
    conn: &mut sqlx::PgConnection,
    journey_id: i64,
) -> anyhow::Result<()> {
    sqlx::query(
        "UPDATE journey_revisions SET cause = 'user_choice' \
         WHERE journey_id = $1 AND revision_no = 1",
    )
    .bind(journey_id)
    .execute(&mut *conn)
    .await?;
    Ok(())
}

/// SQL: whether the owner chose the plan of the journey with the id
/// `{journey_id}` ([`mark_owner_planned`]).
pub(crate) fn owner_planned_sql(journey_id: &str) -> String {
    format!(
        "EXISTS (SELECT 1 FROM journey_revisions op_r \
                 WHERE op_r.journey_id = {journey_id} AND op_r.revision_no = 1 \
                   AND op_r.cause = 'user_choice')"
    )
}

/// One revision leg as served by `GET /Journeys/{id}/revisions`.
#[derive(Debug, Clone, Serialize, sqlx::FromRow, ts_rs::TS)]
#[serde(rename_all = "camelCase")]
pub struct RevisionLeg {
    pub position: i32,
    // Deprecated (DS-534): use `source_leg_public_id`.
    pub source_leg_id: Option<i64>,
    // `source_leg_id`'s opaque id, read when the revisions are served (a
    // revision does not store it): `null` when the leg no longer exists,
    // as a replaced leg does not.
    #[sqlx(default)]
    pub source_leg_public_id: Option<String>,
    #[ts(as = "crate::ts_values::JourneyLegKind")]
    pub kind: String,
    pub train_uid: Option<String>,
    pub service_date: NaiveDate,
    pub atoc_code: Option<String>,
    pub origin_crs: Option<String>,
    pub origin_name: Option<String>,
    pub destination_crs: Option<String>,
    pub destination_name: Option<String>,
    pub booked_departure: Option<DateTime<Utc>>,
    pub booked_arrival: Option<DateTime<Utc>>,
    #[ts(as = "Option<crate::ts_values::TransitMode>")]
    pub transit_mode: Option<String>,
    pub origin_place: Option<String>,
    pub destination_place: Option<String>,
    pub line_name: Option<String>,
    pub planned_departure: Option<DateTime<Utc>>,
    pub planned_arrival: Option<DateTime<Utc>>,
    // Not served (DS-534): no consumer reads it and it counted the
    // tickets table. The column stays for retention (`data::retention`).
    #[serde(skip_serializing)]
    #[ts(skip)]
    pub ticket_ids: Vec<i64>,
    #[ts(as = "crate::ts_values::RevisionLegFate")]
    pub fate: String,
    /// An untracked leg's stops and network ride (DS-237, additive), so
    /// going back to this plan keeps them; `null` otherwise and on a
    /// revision written before them.
    pub origin_stop_id: Option<String>,
    pub destination_stop_id: Option<String>,
    pub transit_network: Option<String>,
    pub transit_line_id: Option<String>,
    pub headsign: Option<String>,
    /// The time window of a leg to be matched to a train, in London's time;
    /// all `null` when it had none, or the plan is from before they were kept
    /// (DS-1373).
    pub depart_after: Option<NaiveTime>,
    pub depart_before: Option<NaiveTime>,
    pub arrive_after: Option<NaiveTime>,
    pub arrive_before: Option<NaiveTime>,
    /// What the leg's train really did. `null` for a leg with no train
    /// (`trainUid` is `null`: which train it was isn't known), for a journey
    /// with a single plan, and when nothing has been recorded.
    #[sqlx(skip)]
    pub record: Option<LegTrainRecord>,
    /// What finds the train's record.
    #[serde(skip)]
    pub trains_id: Option<i64>,
    #[serde(skip)]
    pub revision_id: i64,
}

/// One revision with its legs.
#[derive(Debug, Clone, Serialize, sqlx::FromRow, ts_rs::TS)]
#[serde(rename_all = "camelCase")]
pub struct Revision {
    #[serde(skip)]
    pub id: i64,
    pub revision_no: i32,
    pub created_at: DateTime<Utc>,
    #[ts(as = "crate::ts_values::RevisionReason")]
    pub reason: String,
    #[ts(as = "Option<crate::ts_values::RevisionCause>")]
    pub cause: Option<String>,
    #[ts(as = "Option<crate::ts_values::RevisionFault>")]
    pub fault: Option<String>,
    // Deprecated (DS-534): use `break_public_id`.
    pub break_id: Option<i64>,
    // The break's opaque id; `null` with `break_id`.
    pub break_public_id: Option<String>,
    #[ts(as = "crate::ts_values::RevisionActor")]
    pub actor: String,
    pub is_compensation_baseline: bool,
    #[sqlx(skip)]
    pub legs: Vec<RevisionLeg>,
}

/// Every revision of a journey with its legs, newest first.
pub async fn list_revisions(pool: &PgPool, journey_id: i64) -> anyhow::Result<Vec<Revision>> {
    let mut revisions: Vec<Revision> = sqlx::query_as(
        "SELECT id, revision_no, created_at, reason, \
                CASE WHEN revision_no > 1 THEN cause END AS cause, fault, break_id, \
                (SELECT b.public_id FROM journey_breaks b WHERE b.id = break_id) \
                    AS break_public_id, \
                actor, is_compensation_baseline \
         FROM journey_revisions WHERE journey_id = $1 ORDER BY revision_no DESC",
    )
    .bind(journey_id)
    .fetch_all(pool)
    .await?;
    let ids: Vec<i64> = revisions.iter().map(|r| r.id).collect();
    let legs: Vec<RevisionLeg> = sqlx::query_as(
        "SELECT l.revision_id, l.position, l.source_leg_id, l.kind, l.train_uid, l.service_date, \
                l.atoc_code, l.origin_crs, so.name AS origin_name, l.destination_crs, \
                sd.name AS destination_name, l.booked_departure, l.booked_arrival, \
                l.transit_mode, l.origin_place, l.destination_place, l.line_name, \
                l.planned_departure, l.planned_arrival, l.ticket_ids, l.fate, \
                l.origin_stop_id, l.destination_stop_id, l.transit_network, \
                l.transit_line_id, l.headsign, l.depart_after, l.depart_before, \
                l.arrive_after, l.arrive_before, l.trains_id \
         FROM journey_revision_legs l \
         LEFT JOIN stations so ON so.crs = l.origin_crs \
         LEFT JOIN stations sd ON sd.crs = l.destination_crs \
         WHERE l.revision_id = ANY($1) ORDER BY l.revision_id, l.position",
    )
    .bind(&ids)
    .fetch_all(pool)
    .await?;
    let source_ids: Vec<i64> = legs.iter().filter_map(|leg| leg.source_leg_id).collect();
    let source_public_ids =
        crate::data::public_id::public_ids::<crate::data::public_id::Leg, _>(pool, &source_ids)
            .await?;
    for mut leg in legs {
        leg.source_leg_public_id =
            crate::data::public_id::lookup_opt(&source_public_ids, leg.source_leg_id);
        if let Some(revision) = revisions.iter_mut().find(|r| r.id == leg.revision_id) {
            revision.legs.push(leg);
        }
    }
    Ok(revisions)
}

/// What `GET /Journeys/{id}` adds from the revisions: how many there are,
/// and for each current leg that the latest revision brought in, the legs
/// (of the plan before it) it replaced.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RevisionSummary {
    pub revision_count: i64,
    pub replaced_leg_ids: Vec<i64>,
    pub new_leg_ids: HashSet<i64>,
}

/// [`RevisionSummary`] for one journey.
pub async fn summary(pool: &PgPool, journey_id: i64) -> anyhow::Result<RevisionSummary> {
    let (revision_count,): (i64,) =
        sqlx::query_as("SELECT COUNT(*) FROM journey_revisions WHERE journey_id = $1")
            .bind(journey_id)
            .fetch_one(pool)
            .await?;
    if revision_count < 2 {
        return Ok(RevisionSummary {
            revision_count,
            ..RevisionSummary::default()
        });
    }
    let rows: Vec<(i32, Option<i64>)> = sqlx::query_as(
        "SELECT r.revision_no, l.source_leg_id FROM journey_revisions r \
         JOIN journey_revision_legs l ON l.revision_id = r.id \
         WHERE r.journey_id = $1 \
           AND r.revision_no >= (SELECT MAX(revision_no) - 1 FROM journey_revisions \
                                  WHERE journey_id = $1)",
    )
    .bind(journey_id)
    .fetch_all(pool)
    .await?;
    let newest = rows.iter().map(|(no, _)| *no).max().unwrap_or(0);
    let ids_of = |wanted: i32| -> HashSet<i64> {
        rows.iter()
            .filter(|(no, _)| *no == wanted)
            .filter_map(|(_, id)| *id)
            .collect()
    };
    let (latest_ids, previous_ids) = (ids_of(newest), ids_of(newest - 1));
    let mut replaced_leg_ids: Vec<i64> = previous_ids.difference(&latest_ids).copied().collect();
    replaced_leg_ids.sort_unstable();
    Ok(RevisionSummary {
        revision_count,
        replaced_leg_ids,
        new_leg_ids: latest_ids.difference(&previous_ids).copied().collect(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn another_day_is_another_date_and_more_than_four_hours_apart() {
        let at = |text: &str| Some(text.parse::<DateTime<Utc>>().unwrap());
        // London is an hour ahead of these.
        for (before, after, another) in [
            ("2099-05-04T22:50:00Z", "2099-05-04T23:10:00Z", false),
            ("2099-05-04T22:50:00Z", "2099-05-05T02:50:00Z", false),
            ("2099-05-04T22:50:00Z", "2099-05-05T02:51:00Z", true),
            ("2099-05-04T07:00:00Z", "2099-05-05T07:00:00Z", true),
            ("2099-05-04T07:00:00Z", "2099-05-04T17:00:00Z", false),
            ("2099-05-05T07:00:00Z", "2099-05-04T07:00:00Z", true),
            ("2099-05-04T23:10:00Z", "2099-05-04T22:50:00Z", false),
        ] {
            assert_eq!(
                is_another_day(at(before), at(after)),
                another,
                "{before} {after}"
            );
        }
        assert!(!is_another_day(None, at("2099-05-05T07:00:00Z")));
        assert!(!is_another_day(at("2099-05-05T07:00:00Z"), None));
    }

    #[test]
    fn going_back_is_measured_as_the_plan_it_restored() {
        use Change::{Back, Railways, Theirs};
        let plans = |of: &[(Change, &str)]| -> Vec<PastPlan> {
            of.iter()
                .map(|&(change, train)| PastPlan {
                    change,
                    legs: vec![train.to_string()],
                })
                .collect()
        };
        for (of, against) in [
            (
                vec![(Theirs, "A"), (Theirs, "B"), (Back, "A")],
                vec![0, 1, 2],
            ),
            (
                vec![
                    (Theirs, "A"),
                    (Railways, "B"),
                    (Theirs, "C"),
                    (Back, "B"),
                    (Theirs, "D"),
                    (Back, "B"),
                ],
                vec![0, 0, 2, 0, 4, 0],
            ),
            // The plan it restored isn't found: a plan of its own.
            (
                vec![(Theirs, "A"), (Railways, "B"), (Back, "C"), (Railways, "D")],
                vec![0, 0, 2, 2],
            ),
        ] {
            assert_eq!(baselines(&plans(&of)), against, "{of:?}");
        }
    }

    #[test]
    fn a_passenger_fault_or_chosen_change_moves_the_baseline_and_a_railway_fault_does_not() {
        let mut meta = RevisionMeta::user_choice();
        assert!(meta.moves_baseline());
        meta.fault = "user".to_string();
        assert!(meta.moves_baseline());
        meta.fault = "operator".to_string();
        assert!(!meta.moves_baseline());
        meta.fault = "none".to_string();
        meta.reason = Reason::Revert;
        meta.reverts_to = Some(1);
        assert!(!meta.moves_baseline());
    }
}

#[cfg(test)]
pub(crate) mod db_tests;
