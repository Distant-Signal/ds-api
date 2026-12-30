//! Replacing part of a journey's plan (docs/superpowers/specs/
//! 2026-10-22-mid-journey-changes-design.md §4.4): one transaction under
//! the journey row lock that
//!
//! 1. makes sure the plan as it stands is recorded (revision 1 written or
//!    refreshed if it is still the only one);
//! 2. keeps every leg before the replaced run (same ids, so notification
//!    state, links and the current-leg logic stay put);
//! 3. deletes the replaced legs and inserts the new ones in their place,
//!    moving the later legs along (the two-step renumber
//!    `owned_leg_order_at` uses);
//! 4. releases each replaced train's subscription (DS-93), moving its
//!    tickets to the new train of the same operator (else the first new
//!    train), or keeping them as standalone tickets when there is none:
//!    a replacement never cascades a ticket away;
//! 5. writes the next revision (or, while the journey is still being
//!    planned and no train of it has live data, refreshes revision 1: §4.3)
//!    and resolves the break, or opens one again for an Undo.
//!
//! The new legs are built by `journeys::insert_itinerary_leg`, as
//! `POST /Journeys/itinerary` builds them.

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use sqlx::PgPool;

use crate::data::journey_revisions::{self, RevisionMeta};
use crate::data::journeys::{self, ItineraryLeg, MAX_LEGS_PER_JOURNEY};
use crate::data::regular_plan::{self, NewLeg, OwnerEdits, Placed};

/// One replacement.
#[derive(Debug, Clone)]
pub struct Replacement<'a> {
    pub journey_id: i64,
    pub user_id: &'a str,
    /// The first leg replaced, and the last (inclusive); `None`: just the
    /// first. With `regular`, the legs its owner added to the day stay,
    /// whatever these are (`regular_plan::place`).
    pub from_leg_id: i64,
    pub through_leg_id: Option<i64>,
    pub legs: &'a [ItineraryLeg],
    /// What the new revision records; its `break_id` is resolved
    /// `accepted`.
    pub meta: RevisionMeta,
    /// What happened to the first replaced leg (its fate in the
    /// superseded plan).
    pub trigger_fate: &'a str,
    pub now: DateTime<Utc>,
    /// An `Idempotency-Key` and the request's hash: a repeat answers with
    /// the first response (`journey_idempotency_keys`).
    pub idempotency: Option<(&'a str, &'a str)>,
    /// What stops the replacement: see [`Freeze`].
    pub freeze: Freeze,
    /// A regular journey's day planned by the plan sweep, or picked by its
    /// accept route: written in the same transaction (see [`RegularWrite`]).
    pub regular: Option<RegularWrite<'a>>,
    /// `POST /Journeys/{id}/move`: see [`Move`].
    pub moved: Option<Move<'a>>,
    /// An Undo of the change that accepted this break: open again with it
    /// (`journey_breaks::reopen`).
    pub reopen_break_id: Option<i64>,
}

/// What moving a journey adds to replacing its legs. The regular plan
/// sweep's plan for its old day is cleared in the same transaction, and the
/// new legs are the owner's pick, which the sweep never replaces.
#[derive(Debug, Clone, Copy)]
pub struct Move<'a> {
    /// The journey's legs as the caller read them, all of which are
    /// replaced. [`Replaced::Changed`] when they are others by now.
    pub read_leg_ids: &'a [i64],
    /// For each of the new legs, why its ride's timetable link was left
    /// out, if it was ([`ReplaceResponse::timetable_not_saved`]).
    pub not_saved: &'a [Option<journeys::TimetableNotSaved>],
    /// The leg the open break is about, whose fate is `trigger_fate`. When it
    /// isn't in the plan before, every leg of that is `not_used`.
    pub broken_leg_id: Option<i64>,
}

/// What a replacement may not touch (§11, amended DS-534).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Freeze {
    /// Any replaced leg whose train has arrived (or an untracked leg whose
    /// planned arrival has passed) refuses it: [`Replaced::Travelled`]. A
    /// free choice of another train, a revert, a repeat and a regular
    /// journey's plan.
    Arrived,
    /// Only the miss window of the first replaced leg refuses it
    /// ([`Replaced::MissWindowClosed`]): "I missed this train", a
    /// cancelled train, a missed connection and an accepted break. A later
    /// leg in the replaced range that has already run is replaced too and
    /// its fate in the earlier plan is `not_used`.
    MissWindow,
}

/// What a regular journey's plan (regular journeys spec 2026-11-06 §6.2)
/// writes with a replacement. The replacement is refused
/// ([`Replaced::Changed`]) when `journeys.regular_planned_at` is no longer
/// `read_planned_at` (the plan changed since it was read), when the owner's
/// edits are no longer `read_edits` or the new legs have no place among those
/// they added, when the journey is no longer still being planned (a break, a
/// missed train, or it has started), or, for the sweep (`sweep`), when the
/// owner chose how to travel since (`regular_plan::owner_picked_sql`).
#[derive(Debug, Clone)]
pub struct RegularWrite<'a> {
    /// The plan to store; with `sweep`, its `sweepLegIds` become the new
    /// train legs.
    pub plan: &'a regular_plan::StoredPlan,
    /// `journeys.regular_plan_status` afterwards.
    pub status: &'a str,
    /// `journeys.regular_plan_marker` afterwards; `None` keeps it.
    pub marker: Option<&'a str>,
    pub read_planned_at: Option<DateTime<Utc>>,
    /// The edits `plan` was made for.
    pub read_edits: &'a OwnerEdits,
    /// The sweep committed it: the new train legs are `auto`, as a
    /// sweep-committed leg always is.
    pub sweep: bool,
}

/// What a replacement answers (`POST .../replan/accept`, `.../replace`,
/// `.../revert`, `POST /Journeys/{id}/move`), and what an `Idempotency-Key`
/// replays.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ts_rs::TS)]
#[serde(rename_all = "camelCase")]
pub struct ReplaceResponse {
    // Deprecated (DS-534): use `journey_public_id`.
    pub journey_id: i64,
    // The journey's opaque id. Absent from a response stored before
    // DS-534, which an `Idempotency-Key` replay still reads.
    #[serde(default)]
    pub journey_public_id: String,
    /// The revision now current (1 when revision 1 was refreshed).
    pub revision_no: i32,
    // Deprecated (DS-534): use `new_leg_public_ids`.
    pub new_leg_ids: Vec<i64>,
    // `new_leg_ids`' opaque ids, in the same order. Absent from a response
    // stored before DS-534, which an `Idempotency-Key` replay still reads.
    #[serde(default)]
    pub new_leg_public_ids: Vec<String>,
    /// The revision an Undo goes back to; `None` when the change refreshed
    /// the booked plan (nothing to undo to).
    pub undo_revision_no: Option<i32>,
    /// The new legs whose Tube, DLR or tram ride was saved without its
    /// timetable, as the timetable doesn't have it now. Absent when there
    /// are none; only a move has it (additive, 2026-12-29).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub timetable_not_saved: Option<Vec<LegWithoutTimetable>>,
}

/// A leg a move saved without its timetable link, as `POST
/// /Journeys/itinerary` says it in a leg's `timetableNotSaved`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ts_rs::TS)]
#[serde(rename_all = "camelCase")]
pub struct LegWithoutTimetable {
    pub leg_public_id: String,
    pub reason: journeys::TimetableNotSaved,
}

/// What [`replace`] did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Replaced {
    /// No such journey or leg, or not the caller's.
    NotFound,
    /// `through_leg_id` comes before `from_leg_id`.
    BadRange,
    /// A replaced leg is already travelled (frozen, §11): [`Freeze::Arrived`].
    Travelled,
    /// The first replaced leg's miss window has closed: [`Freeze::MissWindow`].
    MissWindowClosed,
    /// The journey would have more than [`MAX_LEGS_PER_JOURNEY`] legs.
    AtCap,
    /// The same `Idempotency-Key` with a different request.
    IdempotencyConflict,
    /// The same `Idempotency-Key` and request: its first response.
    Replay(serde_json::Value),
    /// A regular journey's plan changed since it was read, the journey is
    /// no longer being planned, or (for the sweep) its owner chose how to
    /// travel ([`RegularWrite`]); or a journey to move has other legs by now
    /// ([`Move`]). Nothing was changed.
    Changed,
    Done {
        /// The revision written; `None` when revision 1 was refreshed.
        revision_id: Option<i64>,
        response: ReplaceResponse,
    },
}

#[derive(Debug, sqlx::FromRow)]
struct LegRow {
    id: i64,
    leg_order: i32,
    train_subscription_id: Option<i64>,
    service_date: chrono::NaiveDate,
}

/// Replaces `from_leg_id ..= through_leg_id` of the journey with `legs`.
/// See the module doc.
pub async fn replace(pool: &PgPool, replacement: &Replacement<'_>) -> anyhow::Result<Replaced> {
    let mut tx = pool.begin().await?;
    let outcome = replace_on(&mut tx, replacement).await?;
    // Not left to the drop: sqlx rolls a dropped transaction back later, on
    // a task of its own, and it holds the key's and the journey's rows.
    if matches!(outcome, Replaced::Done { .. }) {
        tx.commit().await?;
    } else {
        tx.rollback().await?;
    }
    Ok(outcome)
}

/// [`replace`] on `tx`, to be committed only when this is
/// [`Replaced::Done`].
#[expect(
    clippy::too_many_lines,
    reason = "long but linear: one transaction, step by step as the module doc lists"
)]
async fn replace_on(
    tx: &mut sqlx::PgConnection,
    replacement: &Replacement<'_>,
) -> anyhow::Result<Replaced> {
    let Replacement {
        journey_id,
        user_id,
        from_leg_id,
        through_leg_id,
        legs,
        ref meta,
        trigger_fate,
        now,
        idempotency,
        freeze,
        ref regular,
        moved,
        reopen_break_id,
    } = *replacement;
    if let Some((key, hash)) = idempotency {
        match crate::data::delegated::claim_idempotency_key(&mut *tx, user_id, key, hash).await? {
            crate::data::delegated::IdempotencyClaim::Fresh => {}
            crate::data::delegated::IdempotencyClaim::Replay(response) => {
                return Ok(Replaced::Replay(without_replaced_legs(response)));
            }
            crate::data::delegated::IdempotencyClaim::Conflict => {
                return Ok(Replaced::IdempotencyConflict);
            }
            // The journey went with the account.
            crate::data::delegated::IdempotencyClaim::NoAccount => return Ok(Replaced::NotFound),
        }
    } else if !crate::data::account::hold_account(&mut *tx, user_id).await? {
        // The claim holds the account too. Before the journey: a leg's train
        // needs the user's row, which account deletion holds while it
        // deletes the journey.
        return Ok(Replaced::NotFound);
    }
    let owned: Option<(i64,)> =
        sqlx::query_as("SELECT id FROM journeys WHERE id = $1 AND user_id = $2 FOR UPDATE")
            .bind(journey_id)
            .bind(user_id)
            .fetch_optional(&mut *tx)
            .await?;
    if owned.is_none() {
        return Ok(Replaced::NotFound);
    }
    if let Some(regular) = regular {
        let (planned_at, picked): (Option<DateTime<Utc>>, bool) = sqlx::query_as(&format!(
            "SELECT regular_planned_at, {} FROM journeys WHERE id = $1",
            regular_plan::owner_picked_sql("$1")
        ))
        .bind(journey_id)
        .fetch_one(&mut *tx)
        .await?;
        if planned_at != regular.read_planned_at || (regular.sweep && picked) {
            return Ok(Replaced::Changed);
        }
    }
    journeys::lock_journey_trains(
        &mut *tx,
        &[journey_id],
        user_id,
        journeys::itinerary_trains(legs),
    )
    .await?;
    let current: Vec<LegRow> = sqlx::query_as(
        "SELECT id, leg_order, train_subscription_id, service_date FROM journey_legs \
         WHERE journey_id = $1 ORDER BY leg_order FOR UPDATE",
    )
    .bind(journey_id)
    .fetch_all(&mut *tx)
    .await?;
    if let Some(moved) = moved
        && !current
            .iter()
            .map(|leg| &leg.id)
            .eq(moved.read_leg_ids.iter())
    {
        return Ok(Replaced::Changed);
    }
    let mut around = None;
    if let Some(regular) = regular {
        let edits = regular_plan::read_edits(&mut *tx, journey_id).await?;
        if edits != *regular.read_edits {
            return Ok(Replaced::Changed);
        }
        if edits != OwnerEdits::default() {
            let day = regular_plan::read_day(&mut *tx, journey_id).await?;
            let new: Vec<NewLeg<'_>> = legs.iter().map(NewLeg::from).collect();
            around = regular_plan::place(&day, &edits.added, &new);
            if around.is_none() {
                return Ok(Replaced::Changed);
            }
        }
    }
    let (from, through, order) = if let Some(around) = around {
        around
    } else {
        let Some(from) = current.iter().position(|leg| leg.id == from_leg_id) else {
            return Ok(Replaced::NotFound);
        };
        let through = match through_leg_id {
            None => from,
            Some(id) => match current.iter().position(|leg| leg.id == id) {
                None => return Ok(Replaced::NotFound),
                Some(index) if index < from => return Ok(Replaced::BadRange),
                Some(index) => index,
            },
        };
        let order = (0..legs.len()).map(Placed::New).collect();
        (from, through, order)
    };
    let kept_ids: Vec<i64> = order
        .iter()
        .filter_map(|placed| match placed {
            Placed::Kept(id) => Some(*id),
            Placed::New(_) => None,
        })
        .collect();
    let replaced: Vec<&LegRow> = current[from..=through]
        .iter()
        .filter(|leg| !kept_ids.contains(&leg.id))
        .collect();
    let replaced_ids: Vec<i64> = replaced.iter().map(|leg| leg.id).collect();
    match freeze {
        Freeze::Arrived => {
            if !crate::data::journey_breaks::travelled_legs(&mut *tx, &replaced_ids, now)
                .await?
                .is_empty()
            {
                return Ok(Replaced::Travelled);
            }
        }
        Freeze::MissWindow => {
            if !crate::data::journey_breaks::miss_window_open(replaced[0].service_date, now) {
                return Ok(Replaced::MissWindowClosed);
            }
        }
    }
    let remaining = current.len() - (through - from + 1) + order.len();
    if i64::try_from(remaining).unwrap_or(i64::MAX) > MAX_LEGS_PER_JOURNEY || remaining == 0 {
        return Ok(Replaced::AtCap);
    }

    // A journey an older release made may have no revision: its plan is kept
    // as revision 1 first, whose booked times also say whether it has started.
    journey_revisions::ensure_booked(&mut *tx, journey_id).await?;

    // Still being planned (no break, not started, not a missed train), and no
    // train of the plan has live data: this is a planning edit and refreshes
    // revision 1. Otherwise record the plan as it stands first, so the
    // revision this writes supersedes it. A train the traveller says they
    // missed is always its own revision, with the missed leg kept, even before
    // the journey's first departure.
    let planning = meta.break_id.is_none()
        && meta.cause.as_deref() != Some("user_missed")
        && journey_revisions::still_planning(&mut *tx, journey_id, now).await?;
    if regular.is_some() && !planning {
        return Ok(Replaced::Changed);
    }
    let in_place =
        planning && journey_revisions::rewrites_booked(&mut *tx, journey_id, now).await?;
    // Whether the plan before this change can be gone back to.
    let mut undoable = true;
    let mut trigger_fate = trigger_fate;
    let trigger_position = if in_place {
        None
    } else {
        let (previous_id, _) = journey_revisions::prepare_replacement(&mut *tx, journey_id).await?;
        let position: Option<(i32,)> = sqlx::query_as(
            "SELECT position FROM journey_revision_legs \
             WHERE revision_id = $1 AND source_leg_id = $2",
        )
        .bind(previous_id)
        .bind(from_leg_id)
        .fetch_optional(&mut *tx)
        .await?;
        let position = position.map_or(i32::try_from(from + 1)?, |(p,)| p);
        undoable = sqlx::query_scalar(
            "SELECT NOT EXISTS (SELECT 1 FROM journey_revision_legs \
                                WHERE revision_id = $1 AND position >= $2 \
                                  AND kind = 'train' AND train_uid IS NULL)",
        )
        .bind(previous_id)
        .bind(position)
        .fetch_one(&mut *tx)
        .await?;
        let mut trigger_position = position;
        if let Some(broken) = moved.and_then(|moved| moved.broken_leg_id) {
            let broken: Option<i32> = sqlx::query_scalar(
                "SELECT position FROM journey_revision_legs \
                 WHERE revision_id = $1 AND source_leg_id = $2",
            )
            .bind(previous_id)
            .bind(broken)
            .fetch_optional(&mut *tx)
            .await?;
            match broken {
                Some(position) => trigger_position = position,
                None => trigger_fate = "not_used",
            }
        }
        Some(trigger_position)
    };

    let from_order = current[from].leg_order;
    let through_order = current[through].leg_order;
    // What an `Idempotency-Key` retry needs to recognise a replaced leg it
    // is named by its opaque id after the row is gone (see
    // `replaced_legs`).
    let replaced_public_ids = if idempotency.is_some() {
        crate::data::public_id::public_ids::<crate::data::public_id::Leg, _>(
            &mut *tx,
            &replaced_ids,
        )
        .await?
    } else {
        std::collections::HashMap::new()
    };
    sqlx::query("DELETE FROM journey_legs WHERE id = ANY($1)")
        .bind(&replaced_ids)
        .execute(&mut *tx)
        .await?;
    // Later legs move along by the difference, through negative values
    // (`UNIQUE (journey_id, leg_order)` is checked row by row). The
    // replaced run spans at least its own length (orders are distinct), so
    // they land at or after `from_order + order.len()`, clear of the new
    // legs.
    let shift = i32::try_from(order.len())? - i32::try_from(through - from + 1)?;
    if shift != 0 {
        sqlx::query(
            "UPDATE journey_legs SET leg_order = -(leg_order + $3) \
             WHERE journey_id = $1 AND leg_order > $2",
        )
        .bind(journey_id)
        .bind(through_order)
        .bind(shift)
        .execute(&mut *tx)
        .await?;
        sqlx::query(
            "UPDATE journey_legs SET leg_order = -leg_order WHERE journey_id = $1 AND leg_order < 0",
        )
        .bind(journey_id)
        .execute(&mut *tx)
        .await?;
    }
    // Out of the way of the new legs until each gets its place among them.
    if !kept_ids.is_empty() {
        sqlx::query("UPDATE journey_legs SET leg_order = -leg_order WHERE id = ANY($1)")
            .bind(&kept_ids)
            .execute(&mut *tx)
            .await?;
    }
    let mut new_leg_ids = Vec::with_capacity(order.len());
    let mut new_train_leg_ids = Vec::new();
    let mut new_subscriptions: Vec<i64> = Vec::new();
    for (offset, placed) in order.iter().enumerate() {
        let leg_order = from_order + i32::try_from(offset)?;
        let leg = match placed {
            Placed::New(index) => &legs[*index],
            Placed::Kept(id) => {
                sqlx::query("UPDATE journey_legs SET leg_order = $2 WHERE id = $1")
                    .bind(id)
                    .bind(leg_order)
                    .execute(&mut *tx)
                    .await?;
                continue;
            }
        };
        let (leg_id, tracking_id) =
            journeys::insert_itinerary_leg(&mut *tx, journey_id, user_id, leg_order, leg).await?;
        new_leg_ids.push(leg_id);
        if tracking_id.is_some() {
            new_train_leg_ids.push(leg_id);
        }
        new_subscriptions.extend(tracking_id);
    }
    // The tickets a withdrawn train left on the legs replaced: theirs again, on
    // the new train.
    let (loose, others) =
        regular_plan::loose_tickets_of(&mut *tx, journey_id, &replaced_ids).await?;
    let loose_left = (!loose.is_empty() && !new_subscriptions.is_empty()).then_some(others);
    // The only write to the journey's row here: on a second one Postgres checks
    // its reference to the regular journey again, and waits for a pause, which
    // waits for the journey.
    if let Some(regular) = regular {
        let mut plan = regular.plan.clone();
        if loose_left.is_some() {
            plan.loose_tickets.clone_from(&loose_left);
        }
        if regular.sweep {
            sqlx::query("UPDATE journey_legs SET match_mode = 'auto' WHERE id = ANY($1)")
                .bind(&new_train_leg_ids)
                .execute(&mut *tx)
                .await?;
            plan.sweep_leg_ids.clone_from(&new_train_leg_ids);
        } else {
            plan.sweep_leg_ids.clear();
        }
        regular_plan::write(
            &mut *tx,
            journey_id,
            &plan,
            regular.status,
            regular.marker,
            now,
        )
        .await?;
    } else if moved.is_some() {
        sqlx::query(
            "UPDATE journeys SET regular_plan = NULL, regular_plan_status = NULL, \
                    regular_plan_marker = NULL, regular_planned_at = NULL, updated_at = now() \
             WHERE id = $1",
        )
        .bind(journey_id)
        .execute(&mut *tx)
        .await?;
    } else {
        sqlx::query(
            "UPDATE journeys SET updated_at = now(), \
                    regular_plan = CASE WHEN $2::jsonb IS NULL THEN regular_plan \
                        ELSE jsonb_set(regular_plan, '{looseTickets}', $2::jsonb) END \
             WHERE id = $1",
        )
        .bind(journey_id)
        .bind(loose_left.as_ref().map(sqlx::types::Json))
        .execute(&mut *tx)
        .await?;
    }

    // Each replaced train's subscription is released; its tickets go to
    // the new train run by the same operator, else the first new train.
    let mut released: Vec<i64> = Vec::new();
    for old in replaced.iter().filter_map(|leg| leg.train_subscription_id) {
        if released.contains(&old) || new_subscriptions.contains(&old) {
            continue;
        }
        released.push(old);
        let move_to = same_operator_subscription(&mut *tx, old, &new_subscriptions)
            .await?
            .or_else(|| new_subscriptions.first().copied());
        journeys::release_leg_subscription(&mut *tx, user_id, old, move_to, true).await?;
    }
    regular_plan::put_back(&mut *tx, user_id, &loose, &new_subscriptions).await?;

    let previous_no: i32 =
        sqlx::query_scalar("SELECT MAX(revision_no) FROM journey_revisions WHERE journey_id = $1")
            .bind(journey_id)
            .fetch_one(&mut *tx)
            .await?;
    let (revision_id, revision_no) = if let Some(position) = trigger_position {
        let id = journey_revisions::append_revision(
            &mut *tx,
            journey_id,
            meta,
            Some((position, trigger_fate)),
            now,
        )
        .await?;
        let (no,): (i32,) =
            sqlx::query_as("SELECT revision_no FROM journey_revisions WHERE id = $1")
                .bind(id)
                .fetch_one(&mut *tx)
                .await?;
        (Some(id), no)
    } else {
        journey_revisions::refresh_booked(&mut *tx, journey_id).await?;
        (None, 1)
    };
    if planning && meta.actor == "owner" {
        journey_revisions::mark_owner_planned(&mut *tx, journey_id).await?;
    }
    if let Some(break_id) = meta.break_id {
        crate::data::journey_breaks::resolve(&mut *tx, break_id, "accepted", revision_id, None)
            .await?;
    }
    if let Some(break_id) = reopen_break_id {
        crate::data::journey_breaks::reopen(&mut *tx, break_id).await?;
    }
    let journey_public_id: String =
        sqlx::query_scalar("SELECT public_id FROM journeys WHERE id = $1")
            .bind(journey_id)
            .fetch_one(&mut *tx)
            .await?;
    let leg_public_ids = crate::data::public_id::public_ids::<crate::data::public_id::Leg, _>(
        &mut *tx,
        &new_leg_ids,
    )
    .await?;
    let not_saved: Vec<LegWithoutTimetable> = moved
        .map_or(&[][..], |moved| moved.not_saved)
        .iter()
        .zip(&new_leg_ids)
        .filter_map(|(reason, &leg_id)| {
            Some(LegWithoutTimetable {
                leg_public_id: crate::data::public_id::lookup(&leg_public_ids, leg_id),
                reason: (*reason)?,
            })
        })
        .collect();
    let response = ReplaceResponse {
        journey_id,
        journey_public_id,
        revision_no,
        new_leg_public_ids: crate::data::public_id::lookup_all(&leg_public_ids, &new_leg_ids),
        new_leg_ids,
        undo_revision_no: revision_id.filter(|_| undoable).map(|_| previous_no),
        timetable_not_saved: (!not_saved.is_empty()).then_some(not_saved),
    };
    if let Some((key, _)) = idempotency {
        let mut stored = serde_json::to_value(&response)?;
        if let Some(object) = stored.as_object_mut() {
            object.insert(
                REPLACED_LEGS_KEY.to_string(),
                serde_json::Value::Object(
                    replaced_public_ids
                        .iter()
                        .map(|(id, public_id)| (public_id.clone(), serde_json::Value::from(*id)))
                        .collect(),
                ),
            );
        }
        crate::data::delegated::record_idempotent_response(&mut *tx, user_id, key, &stored).await?;
    }
    Ok(Replaced::Done {
        revision_id,
        response,
    })
}

/// The stored response of an earlier request with the same
/// `Idempotency-Key` and body, if any (an accept or a move retried after it
/// went through).
pub async fn replay(
    pool: &PgPool,
    user_id: &str,
    key: &str,
    request_hash: &str,
) -> anyhow::Result<Option<serde_json::Value>> {
    let claim =
        crate::data::delegated::peek_idempotency_key(pool, user_id, key, request_hash).await?;
    Ok(match claim {
        crate::data::delegated::IdempotencyClaim::Replay(response) => {
            Some(without_replaced_legs(response))
        }
        _ => None,
    })
}

/// The key, inside a stored replace response, of the replaced legs' opaque
/// ids mapped to their internal ids. A replace deletes the legs it
/// replaces, so a retry that names one by its `l_` id can no longer look it
/// up; this is what lets it be recognised as the same request. Never
/// served: [`without_replaced_legs`] takes it off a replay.
const REPLACED_LEGS_KEY: &str = "replacedLegs";

/// `response` as the first request answered it.
fn without_replaced_legs(mut response: serde_json::Value) -> serde_json::Value {
    if let Some(object) = response.as_object_mut() {
        object.remove(REPLACED_LEGS_KEY);
    }
    response
}

/// The legs the replace stored under `Idempotency-Key` `key` replaced,
/// opaque id to internal id (empty when there is no such key, no response
/// yet, or a response stored before this was kept).
///
/// A retry after the replace went through names the replaced legs by ids
/// that no longer resolve (their rows are deleted), which would hash as a
/// different request. The handler asks here first, and hashes the internal
/// ids this gives back.
///
/// # Errors
/// The query failed.
pub async fn replaced_legs(
    pool: &PgPool,
    user_id: &str,
    key: &str,
) -> anyhow::Result<std::collections::HashMap<String, i64>> {
    let row: Option<(Option<serde_json::Value>,)> = sqlx::query_as(
        "SELECT response FROM journey_idempotency_keys \
         WHERE user_id = $1 AND idempotency_key = $2",
    )
    .bind(user_id)
    .bind(key)
    .fetch_optional(pool)
    .await?;
    Ok(row
        .and_then(|(response,)| response)
        .and_then(|response| match response.get(REPLACED_LEGS_KEY) {
            Some(serde_json::Value::Object(map)) => Some(
                map.iter()
                    .filter_map(|(public_id, id)| Some((public_id.clone(), id.as_i64()?)))
                    .collect(),
            ),
            _ => None,
        })
        .unwrap_or_default())
}

/// Of `candidates` (new subscriptions), the first whose train has the same
/// operator as subscription `old`'s train, by the timetable's operator.
async fn same_operator_subscription(
    conn: &mut sqlx::PgConnection,
    old: i64,
    candidates: &[i64],
) -> anyhow::Result<Option<i64>> {
    if candidates.is_empty() {
        return Ok(None);
    }
    let rows: Vec<(i64, Option<String>)> = sqlx::query_as(
        "SELECT ts.id, (SELECT MIN(sdd.operator_atoc) FROM schedule_destination_departures sdd \
                         WHERE sdd.service_date = tr.service_date AND sdd.train_uid = tr.train_uid) \
         FROM train_subscriptions ts JOIN trains tr ON tr.id = ts.trains_id \
         WHERE ts.id = ANY($1)",
    )
    .bind(
        std::iter::once(old)
            .chain(candidates.iter().copied())
            .collect::<Vec<_>>(),
    )
    .fetch_all(&mut *conn)
    .await?;
    let operator_of =
        |id: i64| -> Option<&str> { rows.iter().find(|(r, _)| *r == id)?.1.as_deref() };
    let Some(old_operator) = operator_of(old) else {
        return Ok(None);
    };
    Ok(candidates
        .iter()
        .copied()
        .find(|id| operator_of(*id) == Some(old_operator)))
}
