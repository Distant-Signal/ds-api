//! Self-service account deletion and personal-data export (UK legal audit
//! LEG-4, 2026-09-27; UK GDPR Arts. 15, 17 and 20).
//!
//! Every table that holds personal data is keyed to `users(id)`, directly
//! or through a parent row, and every foreign key to `users(id)` has an
//! explicit `ON DELETE` action (migration
//! `20260927060000_users_fk_on_delete_actions.sql`). So deletion is one
//! `DELETE FROM users` plus the two things a cascade cannot express:
//!
//! 1. **Group ownership.** A group belongs to all of its members, not only
//!    to the person who created it. Before the user row goes, the user
//!    leaves every group through the same code path as a voluntary "Leave
//!    group" (`groups::remove_member_in_tx`): an owned group with other
//!    members is handed to the longest-standing admin (else member), and an
//!    owned group with no other members is deleted. `groups.created_by` is
//!    then set to NULL by its FK.
//! 2. **Share links naming the user's journeys, and the calendar feed link.** `unlisted_links` is
//!    polymorphic (`resource_type`/`resource_id`, no FK to `journeys`), so
//!    links pointing at the user's journeys are deleted explicitly, in case
//!    anyone other than the user ever created one.
//!
//! See `docs/personal-data-retention.md` for the full per-table table.
//!
//! # Lock order
//!
//! Every transaction that locks a user's rows takes them in this order, so
//! two of their requests at once never deadlock. Skip what isn't needed;
//! never go back up the list.
//!
//! 1. the user: [`hold_account`], or `FOR UPDATE` in the deletion here;
//! 2. the `Idempotency-Key` (`delegated::claim_idempotency_key`, which holds
//!    the user itself);
//! 3. the quota locks (`data::quota`, which says why they may also come
//!    before the user);
//! 4. a group, then regular journeys, in id order
//!    (`regular_journeys::lock_with_pair`, `journeys::hold_templates_of`,
//!    `regular_journeys::wait_for_new_occurrences`);
//! 5. journeys, in id order (`journeys::lock_journeys_on_train` for a train's);
//! 6. the per-train locks of their trains, in id order
//!    (`journeys::lock_journey_trains`);
//! 7. journey legs;
//! 8. train subscriptions, then their tickets;
//! 9. journey breaks.
//!
//! A group's share quota is the exception: it is counted last, under the rows
//! above, and nothing is locked after it.

use anyhow::Result;
use axum::http::StatusCode;
use chrono::{DateTime, Utc};
use serde::Serialize;
use serde_json::Value;
use sqlx::PgPool;

use crate::data::groups::{self, RemoveMemberOutcome};

/// Every table with a foreign key to `users(id)`. The export covers each
/// one, and `every_users_fk_table_is_exported` (a DB-gated test) fails if a
/// new table referencing `users(id)` is added without being added here and
/// to [`export_account`]. Child tables with no direct `users` FK
/// (`journey_legs`, `journey_revisions` and their `journey_revision_legs`,
/// `journey_template_legs`, `journey_template_skipped_dates`,
/// `journey_template_extra_dates`) are exported
/// nested under their parents.
pub const USER_KEYED_TABLES: &[&str] = &[
    "custom_line_group_grants",
    "custom_lines",
    "delegated_deletions",
    "delegated_grant_confirmations",
    "delegated_grants",
    "group_invite_links",
    "group_journeys",
    "group_members",
    "group_trains",
    "groups",
    "journey_breaks",
    "journey_follows",
    "journey_idempotency_keys",
    "journey_leg_notification_state",
    "journey_templates",
    "journeys",
    "line_notification_state",
    "notification_holds",
    "notification_preferences",
    "personal_api_tokens",
    "pinned_lines",
    "pinned_operators",
    "pinned_stations",
    "push_subscriptions",
    "regular_journey_push_state",
    "regular_journey_summaries",
    "sessions",
    "tracked_train_tickets",
    "train_notification_state",
    "train_subscriptions",
    "unlisted_links",
    "user_away_periods",
    "webhook_destinations",
];

/// The exact confirmation phrase `DELETE /public/account` requires in its
/// body (compared case-insensitively, surrounding whitespace ignored). The
/// frontend asks the user to type it.
pub const DELETE_ACCOUNT_CONFIRMATION: &str = "delete my account";

/// What [`delete_account`] did to the groups the user belonged to, for the
/// route's log line and the tests.
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AccountDeletion {
    /// Groups the user left that carry on for their other members.
    pub groups_left: u32,
    /// Of those, groups the user owned whose ownership was handed over.
    pub groups_transferred: u32,
    /// Groups the user owned alone, which were deleted.
    pub groups_deleted: u32,
}

/// Deletes `user_id` and all of their personal data in one transaction.
/// Returns `Ok(None)` if there is no such user (already deleted).
///
/// The user row is locked first (`FOR UPDATE`), so a concurrent request on
/// one of the user's still-live sessions that inserts a new row keyed to
/// them waits on its FK check and then fails, rather than leaving an
/// orphan behind this transaction.
///
/// A request that locks something else of the user's before their row
/// ([`hold_account`]) can deadlock with this. When Postgres stops this one,
/// it is run once more from the start: nothing of the first run is left, as
/// everything it does is in the transaction.
pub async fn delete_account(pool: &PgPool, user_id: &str) -> Result<Option<AccountDeletion>> {
    match delete_account_once(pool, user_id).await {
        Err(err) if is_deadlock(&err) => {
            tracing::warn!("account deletion met a deadlock; running it once more");
            delete_account_once(pool, user_id).await
        }
        result => result,
    }
}

/// Whether Postgres stopped the transaction to end a deadlock (SQLSTATE
/// 40P01, `deadlock_detected`).
fn is_deadlock(err: &anyhow::Error) -> bool {
    err.chain().any(|cause| {
        matches!(
            cause.downcast_ref::<sqlx::Error>(),
            Some(sqlx::Error::Database(db)) if db.code().as_deref() == Some("40P01")
        )
    })
}

/// Locks the user's row against [`delete_account`] until the transaction
/// ends. Call it before locking anything else of theirs: the deletion locks
/// their row first too, then the rest in an order of its own. Whether the
/// account is there.
pub(crate) async fn hold_account(conn: &mut sqlx::PgConnection, user_id: &str) -> Result<bool> {
    let user: Option<i32> = sqlx::query_scalar("SELECT 1 FROM users WHERE id = $1 FOR KEY SHARE")
        .bind(user_id)
        .fetch_optional(conn)
        .await?;
    Ok(user.is_some())
}

/// The 401 for an account deleted while its request ran, as a session of it
/// gets afterwards.
pub(crate) const NO_ACCOUNT: &str = "session expired or unknown";

/// The user's account was deleted while their request ran
/// ([`require_account`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct AccountDeleted;

impl std::fmt::Display for AccountDeleted {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("the account was deleted while the request ran")
    }
}

impl std::error::Error for AccountDeleted {}

/// [`hold_account`], failing with [`AccountDeleted`] when there is no such
/// user. A route's error helper asks [`deleted_response_for`].
pub(crate) async fn require_account(conn: &mut sqlx::PgConnection, user_id: &str) -> Result<()> {
    anyhow::ensure!(hold_account(conn, user_id).await?, AccountDeleted);
    Ok(())
}

/// The `401` when `err` is an [`AccountDeleted`].
pub(crate) fn deleted_response_for(err: &anyhow::Error) -> Option<(StatusCode, String)> {
    err.is::<AccountDeleted>()
        .then(|| (StatusCode::UNAUTHORIZED, NO_ACCOUNT.to_owned()))
}

async fn delete_account_once(pool: &PgPool, user_id: &str) -> Result<Option<AccountDeletion>> {
    let mut tx = pool.begin().await?;
    let locked: Option<(String,)> = sqlx::query_as("SELECT id FROM users WHERE id = $1 FOR UPDATE")
        .bind(user_id)
        .fetch_optional(&mut *tx)
        .await?;
    if locked.is_none() {
        tx.rollback().await?;
        return Ok(None);
    }

    let mut outcome = AccountDeletion::default();
    // Sorted, so two deletions touching the same groups take the `groups`
    // row locks (`remove_member_in_tx`'s `FOR UPDATE`) in the same order.
    let group_ids: Vec<String> = sqlx::query_scalar(
        "SELECT group_id FROM group_members WHERE user_id = $1 ORDER BY group_id",
    )
    .bind(user_id)
    .fetch_all(&mut *tx)
    .await?;
    for group_id in group_ids {
        match groups::remove_member_in_tx(&mut tx, &group_id, user_id, true).await? {
            RemoveMemberOutcome::Removed { new_owner } => {
                outcome.groups_left += 1;
                if new_owner.is_some() {
                    outcome.groups_transferred += 1;
                }
            }
            RemoveMemberOutcome::GroupDeleted => outcome.groups_deleted += 1,
            // Raced with a concurrent leave: nothing left to do.
            RemoveMemberOutcome::NotAMember => {}
            // Unreachable with `remover_is_target = true`, and
            // `remove_member_in_tx` deletes a sole owner's group.
            RemoveMemberOutcome::OwnerCannotBeRemoved
            | RemoveMemberOutcome::SoleOwnerMustDelete => {
                anyhow::bail!("remove_member refused a self-removal from group {group_id}")
            }
        }
    }

    sqlx::query(
        "DELETE FROM unlisted_links \
         WHERE resource_type = 'journey' \
           AND resource_id IN (SELECT id::text FROM journeys WHERE user_id = $1)",
    )
    .bind(user_id)
    .execute(&mut *tx)
    .await?;

    // The calendar feed link (docs/calendar-feed.md) names the user as its
    // `resource_id`; its `created_by` FK would remove it with the user, but
    // a live secret link to the user's journeys is worth deleting by name.
    sqlx::query("DELETE FROM unlisted_links WHERE resource_type = $1 AND resource_id = $2")
        .bind(crate::data::calendar_feed::RESOURCE_TYPE)
        .bind(user_id)
        .execute(&mut *tx)
        .await?;

    // Cascades to every other table in `USER_KEYED_TABLES` (and on to
    // their children); `groups.created_by` is set to NULL.
    sqlx::query("DELETE FROM users WHERE id = $1")
        .bind(user_id)
        .execute(&mut *tx)
        .await?;

    tx.commit().await?;
    Ok(Some(outcome))
}

/// Everything `export_account` returns: every row of personal data held
/// about the user, one key per category. Rows are each table's own columns
/// (`to_jsonb`, so `snake_case` column names), minus the few columns listed
/// in `omitted`, which are security credentials rather than information
/// about the user.
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AccountExport {
    pub format_version: u32,
    pub exported_at: DateTime<Utc>,
    pub account: Value,
    pub sessions: Value,
    pub push_subscriptions: Value,
    pub pinned_lines: Value,
    pub pinned_stations: Value,
    pub pinned_operators: Value,
    pub custom_lines: Value,
    pub custom_line_group_grants: Value,
    pub tracked_trains: Value,
    pub tickets: Value,
    /// Each journey with its legs and its plan revisions (the booked plan
    /// and every change since, each with its legs).
    pub journeys: Value,
    /// Every time one of the user's journeys stopped working, with the
    /// alternatives suggested and what the user did.
    pub journey_breaks: Value,
    /// The suggestion push opt-out (absent row: on).
    pub notification_preferences: Value,
    pub journey_templates: Value,
    /// Time away: dates none of the user's regular journeys runs on.
    pub time_away: Value,
    pub group_memberships: Value,
    pub group_shared_trains: Value,
    pub group_shared_journeys: Value,
    /// Journeys shared with the user that they follow (DS-146): which
    /// journey, since when and through which group, or "link". Not the
    /// journey itself, which is its owner's data, nor the link's hash.
    pub journey_follows: Value,
    pub share_links: Value,
    pub group_invite_links: Value,
    /// Delegated access (docs/connected-apps.md): every grant, active or
    /// revoked, and the consent page's pending confirmations.
    pub connected_apps: Value,
    pub connected_app_confirmations: Value,
    /// Journeys a connected app deleted in the last 30 days.
    pub connected_app_deletions: Value,
    /// The user's own recently deleted journeys (DS-474), kept
    /// `RECENTLY_DELETED_RETENTION_DAYS` to save again.
    pub recently_deleted_journeys: Value,
    /// `Idempotency-Key`s of the last 24 hours' itinerary saves.
    pub journey_save_keys: Value,
    /// Personal API tokens (docs/specs/personal-api-tokens.md §8.5): every
    /// token, working or ended, without its hash.
    pub personal_api_tokens: Value,
    /// Outbound webhook destinations (DS-415): address, name, state and
    /// last result, without the encrypted signing secret.
    pub webhook_destinations: Value,
    pub notification_state: NotificationStateExport,
    pub omitted: Vec<&'static str>,
    pub notes: Vec<&'static str>,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct NotificationStateExport {
    pub trains: Value,
    pub lines: Value,
    pub journey_legs: Value,
    /// Pushes held for the user's quiet hours, not sent yet (DS-153).
    pub held: Value,
    /// Leave-by pushes sent per journey (regular journeys, phase 2).
    pub leave_by: Value,
    /// Morning summaries sent, by day (kept 7 days).
    pub morning_summaries: Value,
}

/// Runs `inner` (a query yielding one `jsonb` column per row, with `$1`
/// bound to the user id) and returns its rows as a JSON array.
async fn rows(pool: &PgPool, inner: &str, user_id: &str) -> Result<Value> {
    let sql = format!("SELECT COALESCE(jsonb_agg(q.j), '[]'::jsonb) FROM ({inner}) AS q(j)");
    Ok(sqlx::query_scalar(&sql)
        .bind(user_id)
        .fetch_one(pool)
        .await?)
}

/// Builds the user's personal-data export (UK GDPR Arts. 15 and 20).
/// Returns `Ok(None)` if there is no such user.
#[expect(
    clippy::too_many_lines,
    reason = "long but linear; splitting it would scatter its shared state across helpers"
)]
pub async fn export_account(pool: &PgPool, user_id: &str) -> Result<Option<AccountExport>> {
    let account: Option<Value> =
        sqlx::query_scalar("SELECT to_jsonb(u) FROM users u WHERE id = $1")
            .bind(user_id)
            .fetch_optional(pool)
            .await?;
    let Some(account) = account else {
        return Ok(None);
    };

    Ok(Some(AccountExport {
        format_version: 1,
        exported_at: Utc::now(),
        account,
        sessions: rows(
            pool,
            "SELECT to_jsonb(s) - 'id' - 'refresh_token' FROM sessions s \
             WHERE user_id = $1 ORDER BY created_at",
            user_id,
        )
        .await?,
        push_subscriptions: rows(
            pool,
            "SELECT to_jsonb(p) - 'p256dh' - 'auth' FROM push_subscriptions p \
             WHERE user_id = $1 ORDER BY id",
            user_id,
        )
        .await?,
        pinned_lines: rows(
            pool,
            "SELECT to_jsonb(p) FROM pinned_lines p WHERE user_id = $1 ORDER BY pinned_at",
            user_id,
        )
        .await?,
        pinned_stations: rows(
            pool,
            "SELECT to_jsonb(p) FROM pinned_stations p WHERE user_id = $1 ORDER BY pinned_at",
            user_id,
        )
        .await?,
        pinned_operators: rows(
            pool,
            "SELECT to_jsonb(p) FROM pinned_operators p WHERE user_id = $1 ORDER BY pinned_at",
            user_id,
        )
        .await?,
        custom_lines: rows(
            pool,
            "SELECT to_jsonb(c) FROM custom_lines c WHERE user_id = $1 ORDER BY created_at",
            user_id,
        )
        .await?,
        custom_line_group_grants: rows(
            pool,
            "SELECT to_jsonb(g) FROM custom_line_group_grants g \
             WHERE granted_by = $1 ORDER BY granted_at",
            user_id,
        )
        .await?,
        tracked_trains: rows(
            pool,
            "SELECT to_jsonb(t) FROM train_subscriptions t \
             WHERE user_id = $1 ORDER BY service_date, id",
            user_id,
        )
        .await?,
        tickets: rows(
            pool,
            "SELECT to_jsonb(t) FROM tracked_train_tickets t WHERE user_id = $1 ORDER BY id",
            user_id,
        )
        .await?,
        journeys: rows(
            pool,
            "SELECT to_jsonb(j) || jsonb_build_object( \
                 'legs', (SELECT COALESCE(jsonb_agg(to_jsonb(l) ORDER BY l.leg_order), '[]'::jsonb) \
                          FROM journey_legs l WHERE l.journey_id = j.id), \
                 'revisions', (SELECT COALESCE(jsonb_agg(to_jsonb(r) || jsonb_build_object( \
                                   'legs', (SELECT COALESCE(jsonb_agg(to_jsonb(rl) ORDER BY rl.position), '[]'::jsonb) \
                                            FROM journey_revision_legs rl WHERE rl.revision_id = r.id)) \
                               ORDER BY r.revision_no), '[]'::jsonb) \
                          FROM journey_revisions r WHERE r.journey_id = j.id), \
                 'train_records', (SELECT COALESCE(jsonb_agg(to_jsonb(tr) - 'journey_id' \
                               ORDER BY tr.service_date, tr.trains_id), '[]'::jsonb) \
                          FROM journey_train_records tr WHERE tr.journey_id = j.id)) \
             FROM journeys j WHERE user_id = $1 ORDER BY id",
            user_id,
        )
        .await?,
        journey_breaks: rows(
            pool,
            "SELECT to_jsonb(b) FROM journey_breaks b WHERE user_id = $1 ORDER BY id",
            user_id,
        )
        .await?,
        notification_preferences: rows(
            pool,
            "SELECT to_jsonb(p) FROM notification_preferences p WHERE user_id = $1",
            user_id,
        )
        .await?,
        journey_templates: rows(
            pool,
            "SELECT to_jsonb(t) || jsonb_build_object( \
                 'legs', (SELECT COALESCE(jsonb_agg(to_jsonb(l) ORDER BY l.leg_order), '[]'::jsonb) \
                          FROM journey_template_legs l WHERE l.template_id = t.id), \
                 'skipped_dates', (SELECT COALESCE(jsonb_agg(to_jsonb(s) ORDER BY s.service_date), '[]'::jsonb) \
                          FROM journey_template_skipped_dates s WHERE s.template_id = t.id), \
                 'extra_dates', (SELECT COALESCE(jsonb_agg(e.service_date ORDER BY e.service_date), '[]'::jsonb) \
                          FROM journey_template_extra_dates e WHERE e.template_id = t.id), \
                 'day_overrides', (SELECT COALESCE(jsonb_agg(to_jsonb(o) - 'template_id' ORDER BY o.weekday), '[]'::jsonb) \
                          FROM journey_template_day_overrides o WHERE o.template_id = t.id)) \
             FROM journey_templates t WHERE user_id = $1 ORDER BY id",
            user_id,
        )
        .await?,
        time_away: rows(
            pool,
            "SELECT to_jsonb(a) FROM user_away_periods a WHERE user_id = $1 \
             ORDER BY starts_on, id",
            user_id,
        )
        .await?,
        // Only the user's own membership rows and each group's name --
        // other members' names are their personal data, not this user's.
        group_memberships: rows(
            pool,
            "SELECT jsonb_build_object( \
                 'group_id', g.id, 'group_name', g.name, 'role', m.role, \
                 'joined_at', m.joined_at, 'group_created_by_you', g.created_by IS NOT DISTINCT FROM $1) \
             FROM group_members m JOIN groups g ON g.id = m.group_id \
             WHERE m.user_id = $1 ORDER BY m.joined_at",
            user_id,
        )
        .await?,
        group_shared_trains: rows(
            pool,
            "SELECT to_jsonb(g) FROM group_trains g WHERE added_by = $1 ORDER BY added_at",
            user_id,
        )
        .await?,
        group_shared_journeys: rows(
            pool,
            "SELECT to_jsonb(g) FROM group_journeys g WHERE added_by = $1 ORDER BY added_at",
            user_id,
        )
        .await?,
        journey_follows: rows(
            pool,
            "SELECT jsonb_build_object( \
                 'journey_id', f.journey_id, 'followed_at', f.created_at, \
                 'via', CASE WHEN f.group_id IS NULL THEN 'link' ELSE 'group' END, \
                 'group_id', f.group_id) \
             FROM journey_follows f WHERE f.user_id = $1 ORDER BY f.created_at",
            user_id,
        )
        .await?,
        share_links: rows(
            pool,
            "SELECT to_jsonb(u) - 'token_hash' FROM unlisted_links u \
             WHERE created_by = $1 ORDER BY created_at",
            user_id,
        )
        .await?,
        group_invite_links: rows(
            pool,
            "SELECT to_jsonb(i) - 'token_hash' FROM group_invite_links i \
             WHERE created_by = $1 ORDER BY created_at",
            user_id,
        )
        .await?,
        connected_apps: rows(
            pool,
            "SELECT to_jsonb(g) FROM delegated_grants g WHERE user_id = $1 ORDER BY id",
            user_id,
        )
        .await?,
        connected_app_confirmations: rows(
            pool,
            "SELECT to_jsonb(c) - 'token_hash' - 'session_id' FROM delegated_grant_confirmations c \
             WHERE user_id = $1 ORDER BY created_at",
            user_id,
        )
        .await?,
        connected_app_deletions: rows(
            pool,
            "SELECT to_jsonb(d) FROM delegated_deletions d \
             WHERE user_id = $1 AND client <> 'web' ORDER BY id",
            user_id,
        )
        .await?,
        recently_deleted_journeys: rows(
            pool,
            "SELECT to_jsonb(d) - 'grant_id' FROM delegated_deletions d \
             WHERE user_id = $1 AND client = 'web' ORDER BY id",
            user_id,
        )
        .await?,
        journey_save_keys: rows(
            pool,
            "SELECT to_jsonb(k) FROM journey_idempotency_keys k \
             WHERE user_id = $1 ORDER BY created_at",
            user_id,
        )
        .await?,
        personal_api_tokens: rows(
            pool,
            "SELECT to_jsonb(t) - 'token_hash' FROM personal_api_tokens t \
             WHERE user_id = $1 ORDER BY id",
            user_id,
        )
        .await?,
        webhook_destinations: rows(
            pool,
            "SELECT to_jsonb(w) - 'secret_ciphertext' - 'secret_nonce' - 'secret_key_id' \
             FROM webhook_destinations w WHERE user_id = $1 ORDER BY id",
            user_id,
        )
        .await?,
        notification_state: NotificationStateExport {
            trains: rows(
                pool,
                "SELECT to_jsonb(n) FROM train_notification_state n WHERE user_id = $1",
                user_id,
            )
            .await?,
            lines: rows(
                pool,
                "SELECT to_jsonb(n) FROM line_notification_state n WHERE user_id = $1",
                user_id,
            )
            .await?,
            journey_legs: rows(
                pool,
                "SELECT to_jsonb(n) FROM journey_leg_notification_state n WHERE user_id = $1",
                user_id,
            )
            .await?,
            held: rows(
                pool,
                "SELECT to_jsonb(h) FROM notification_holds h WHERE user_id = $1 \
                 ORDER BY decided_at",
                user_id,
            )
            .await?,
            leave_by: rows(
                pool,
                "SELECT to_jsonb(s) FROM regular_journey_push_state s WHERE user_id = $1 \
                 ORDER BY journey_id",
                user_id,
            )
            .await?,
            morning_summaries: rows(
                pool,
                "SELECT to_jsonb(s) FROM regular_journey_summaries s WHERE user_id = $1 \
                 ORDER BY service_date",
                user_id,
            )
            .await?,
        },
        omitted: vec![
            "sessions.id and sessions.refresh_token: hashed session credentials",
            "push_subscriptions.p256dh and push_subscriptions.auth: your browser's push encryption keys",
            "share_links.token_hash and group_invite_links.token_hash: hashed link credentials",
            "connected_app_confirmations.token_hash and session_id: a hashed one-time credential \
             and the hashed session it belongs to",
            "personal_api_tokens.token_hash: the hashed token",
            "webhook_destinations.secret_ciphertext, secret_nonce and secret_key_id: the encrypted \
             signing secret or access token",
        ],
        notes: vec![
            "Your login identity (name, username, email) comes from the single sign-on provider; \
             it holds its own copy, which this export does not include.",
            "Apple Wallet passes are read in memory and never stored; only the ticket details \
             listed under `tickets` are kept, each on a journey leg's train (`trackedTrainId`).",
            "Database backups are encrypted and kept for 7 days.",
        ],
    }))
}

#[cfg(test)]
#[expect(
    clippy::too_many_lines,
    reason = "test code: scenario tests read top to bottom"
)]
pub(crate) mod db_tests {
    use super::*;
    use sqlx::postgres::PgPoolOptions;

    pub(crate) async fn connect() -> PgPool {
        let database_url =
            std::env::var("DATABASE_URL").expect("DATABASE_URL must be set to run this test");
        PgPoolOptions::new()
            .connect(&database_url)
            .await
            .expect("connect to postgres")
    }

    async fn exec(pool: &PgPool, sql: &str, binds: &[&str]) {
        let mut query = sqlx::query(sql);
        for bind in binds {
            query = query.bind(*bind);
        }
        query
            .execute(pool)
            .await
            .unwrap_or_else(|err| panic!("{sql}: {err}"));
    }

    async fn scalar_i64(pool: &PgPool, sql: &str, binds: &[&str]) -> i64 {
        let mut query = sqlx::query_scalar::<_, i64>(sql);
        for bind in binds {
            query = query.bind(*bind);
        }
        query
            .fetch_one(pool)
            .await
            .unwrap_or_else(|err| panic!("{sql}: {err}"))
    }

    pub(crate) async fn seed_user(pool: &PgPool, id: &str) {
        exec(
            pool,
            "INSERT INTO users (id, name, username) VALUES ($1, 'Name ' || $1, $1)",
            &[id],
        )
        .await;
    }

    /// Removes any leftovers from a previous failed run of a test using
    /// the `prefix` user ids.
    pub(crate) async fn cleanup(pool: &PgPool, prefix: &str) {
        let pattern = format!("{prefix}%");
        exec(pool, "DELETE FROM groups WHERE id LIKE $1", &[&pattern]).await;
        exec(pool, "DELETE FROM users WHERE id LIKE $1", &[&pattern]).await;
    }

    /// Gives `user` one or more rows in EVERY table keyed to users(id)
    /// (and every child table), as if they had used every feature:
    /// sessions, push, pins, a custom line granted to a group, a tracked
    /// train with a ticket and notification state, a standalone ticket, a
    /// journey with a leg and a share link, a template with a leg and a
    /// skipped date, three groups (one owned with another member, one owned
    /// alone, one owned by `other` that `user` joined) with invite links
    /// and shared trains/journeys.
    pub(crate) async fn seed_every_feature(pool: &PgPool, user: &str, other: &str) {
        let u = &[user][..];
        seed_user(pool, user).await;
        seed_user(pool, other).await;
        exec(pool, "INSERT INTO sessions (id, user_id, expires_at) VALUES ('sess-' || $1, $1, NOW() + INTERVAL '1 day')", u).await;
        exec(pool, "INSERT INTO push_subscriptions (user_id, endpoint, p256dh, auth) VALUES ($1, 'https://push.example/' || $1, 'k', 'a')", u).await;
        exec(
            pool,
            "INSERT INTO pinned_lines (user_id, line_id) VALUES ($1, 'line-' || $1)",
            u,
        )
        .await;
        exec(
            pool,
            "INSERT INTO pinned_stations (user_id, crs) VALUES ($1, 'KGX')",
            u,
        )
        .await;
        exec(
            pool,
            "INSERT INTO pinned_operators (user_id, operator_code) VALUES ($1, 'GR')",
            u,
        )
        .await;
        exec(pool, "INSERT INTO line_notification_state (user_id, line_id, last_notified_severity_rank, last_notified_at) VALUES ($1, 'line-' || $1, 1, NOW())", u).await;
        exec(pool, "INSERT INTO custom_lines (id, name, user_id, stations) VALUES ('cl-' || $1, 'My line', $1, '{KGX}')", u).await;

        exec(pool, "INSERT INTO train_subscriptions (user_id, service_date, resolution_status) VALUES ($1, CURRENT_DATE, 'pending')", u).await;
        let sub = format!(
            "(SELECT id FROM train_subscriptions WHERE user_id = '{user}' ORDER BY id LIMIT 1)"
        );
        exec(pool, &format!("INSERT INTO tracked_train_tickets (tracked_train_id, user_id, source) VALUES ({sub}, $1, 'manual')"), u).await;
        exec(
            pool,
            "INSERT INTO tracked_train_tickets (user_id, source) VALUES ($1, 'manual')",
            u,
        )
        .await;
        exec(pool, &format!("INSERT INTO train_notification_state (user_id, tracked_train_id, last_notified_status, last_notified_at) VALUES ($1, {sub}, 'on_time', NOW())"), u).await;

        exec(
            pool,
            "INSERT INTO journey_templates (user_id, custom_name) VALUES ($1, 'Commute')",
            u,
        )
        .await;
        let tmpl = format!("(SELECT id FROM journey_templates WHERE user_id = '{user}' LIMIT 1)");
        exec(pool, &format!("INSERT INTO journey_template_legs (template_id, leg_order, origin_crs, destination_crs) VALUES ({tmpl}, 0, 'KGX', 'YRK')"), &[]).await;
        exec(pool, &format!("INSERT INTO journey_template_skipped_dates (template_id, service_date) VALUES ({tmpl}, CURRENT_DATE)"), &[]).await;
        exec(pool, &format!("INSERT INTO journey_template_extra_dates (template_id, service_date) VALUES ({tmpl}, CURRENT_DATE + 7)"), &[]).await;
        exec(pool, &format!("INSERT INTO journeys (user_id, custom_name, source_template_id) VALUES ($1, 'Trip', {tmpl})"), u).await;
        let journey = format!("(SELECT id FROM journeys WHERE user_id = '{user}' LIMIT 1)");
        exec(pool, &format!("INSERT INTO journey_legs (journey_id, leg_order, service_date, train_subscription_id) VALUES ({journey}, 0, CURRENT_DATE, {sub})"), &[]).await;
        let leg = format!("(SELECT id FROM journey_legs WHERE journey_id = {journey} LIMIT 1)");
        // The leg's copy of its train (`data::leg_snapshot`): personal data
        // the export carries and the deletion removes.
        exec(pool, &format!("UPDATE journey_legs SET final_train_uid = 'SNAP-' || $1, final_snapshot_at = NOW(), final_snapshot = jsonb_build_object('v', 1, 'source', 'live', 'capturedAt', NOW(), 'trainUid', 'SNAP-' || $1, 'serviceDate', CURRENT_DATE, 'callingPoints', '[]'::jsonb) WHERE id = {leg}"), u).await;
        exec(pool, &format!("INSERT INTO journey_leg_notification_state (user_id, journey_leg_id, last_notified_skipped, last_notified_at) VALUES ($1, {leg}, false, NOW())"), u).await;
        // Regular journeys' leave-by bookkeeping and a morning summary.
        exec(pool, &format!("INSERT INTO regular_journey_push_state (journey_id, user_id, leave_leg_id, leave_by_sent, leave_by_sent_at, pushes) VALUES ({journey}, $1, {leg}, NOW(), NOW(), 1)"), u).await;
        exec(pool, "INSERT INTO regular_journey_summaries (user_id, service_date, sent_at) VALUES ($1, CURRENT_DATE, NOW())", u).await;
        exec(pool, "INSERT INTO user_away_periods (user_id, starts_on, ends_on, label) VALUES ($1, CURRENT_DATE, CURRENT_DATE + 3, 'Holiday')", u).await;
        exec(pool, &format!("INSERT INTO unlisted_links (token_hash, resource_type, resource_id, created_by) VALUES ('tok-' || $1, 'journey', {journey}::text, $1)"), u).await;
        // Mid-journey changes: a booked revision, a break and the opt-out.
        exec(pool, &format!("INSERT INTO journey_revisions (journey_id, revision_no, reason, actor, is_compensation_baseline) VALUES ({journey}, 1, 'booked', 'owner', TRUE)"), &[]).await;
        exec(pool, &format!("INSERT INTO journey_revision_legs (revision_id, position, kind, service_date) VALUES ((SELECT id FROM journey_revisions WHERE journey_id = {journey}), 1, 'train', CURRENT_DATE)"), &[]).await;
        exec(pool, &format!("INSERT INTO journey_train_records (journey_id, trains_id, train_uid, service_date, state, provenance, record, completed_at) VALUES ({journey}, 1, 'REC-' || $1, CURRENT_DATE, 'final', 'recorded', '{{\"v\": 1}}', NOW())"), u).await;
        exec(pool, &format!("INSERT INTO journey_breaks (journey_id, user_id, cause, fault, severity, break_position, fingerprint) VALUES ({journey}, $1, 'user_missed', 'user', 1, 1, 'f')"), u).await;
        exec(pool, "INSERT INTO notification_preferences (user_id, journey_suggestions) VALUES ($1, FALSE)", u).await;
        exec(pool, "INSERT INTO notification_holds (user_id, target, line_id, line_rank, title, body, url, tag, decided_at, expires_at) VALUES ($1, 'line:line-' || $1, 'line-' || $1, 2, 't', 'b', '/lines', 'line', NOW(), NOW() + INTERVAL '1 day')", u).await;
        // Delegated access: a grant, a pending consent confirmation, a
        // delegated delete and an itinerary Idempotency-Key.
        exec(pool, "INSERT INTO delegated_grants (user_id, client, client_display_name, scopes) VALUES ($1, 'ds-mcp', 'Assistant', '{journeys:read}')", u).await;
        exec(pool, "INSERT INTO delegated_grant_confirmations (token_hash, session_id, user_id, client, expires_at) VALUES (encode(sha256(convert_to('conf-' || $1, 'UTF8')), 'hex'), 'sess-' || $1, $1, 'ds-mcp', NOW() + INTERVAL '10 minutes')", u).await;
        exec(pool, "INSERT INTO delegated_deletions (user_id, client, grant_id, journey_id, summary) VALUES ($1, 'ds-mcp', (SELECT id FROM delegated_grants WHERE user_id = $1 LIMIT 1), 0, '{\"legs\": []}')", u).await;
        // A journey the user deleted themselves (Recently deleted).
        exec(pool, "INSERT INTO delegated_deletions (user_id, client, grant_id, journey_id, summary) VALUES ($1, 'web', NULL, 0, '{\"legs\": []}')", u).await;
        exec(pool, "INSERT INTO journey_idempotency_keys (user_id, idempotency_key, request_hash, response) VALUES ($1, 'key-' || $1, repeat('a', 64), '{}')", u).await;
        // A personal API token (its hash must never be exported).
        exec(pool, "INSERT INTO personal_api_tokens (user_id, name, token_hash, hint, scopes, expires_at) VALUES ($1, 'Display', sha256(convert_to('ptok-' || $1, 'UTF8')), 'AbC1', '{lines:read}', NOW() + INTERVAL '90 days')", u).await;
        exec(pool, "INSERT INTO webhook_destinations (user_id, kind, name, url) VALUES ($1, 'generic', 'Hook', 'https://hooks.example/' || $1)", u).await;

        // Owned, with another member (an admin who should inherit it).
        let shared = format!("{user}-g-shared");
        let alone = format!("{user}-g-alone");
        let joined = format!("{user}-g-joined");
        for (group, owner) in [(&shared, user), (&alone, user), (&joined, other)] {
            exec(
                pool,
                "INSERT INTO groups (id, name, created_by) VALUES ($1, $1, $2)",
                &[group, owner],
            )
            .await;
            exec(
                pool,
                "INSERT INTO group_members (group_id, user_id, role) VALUES ($1, $2, 'owner')",
                &[group, owner],
            )
            .await;
        }
        exec(
            pool,
            "INSERT INTO group_members (group_id, user_id, role) VALUES ($1, $2, 'admin')",
            &[&shared, other],
        )
        .await;
        exec(
            pool,
            "INSERT INTO group_members (group_id, user_id, role) VALUES ($1, $2, 'member')",
            &[&joined, user],
        )
        .await;
        for group in [&shared, &joined] {
            exec(pool, "INSERT INTO group_invite_links (token_hash, group_id, created_by, expires_at) VALUES ('inv-' || $1, $1, $2, NOW() + INTERVAL '1 day')", &[group, user]).await;
            exec(pool, &format!("INSERT INTO group_trains (group_id, train_subscription_id, added_by) VALUES ($1, {sub}, $2)"), &[group, user]).await;
            exec(pool, &format!("INSERT INTO group_journeys (group_id, journey_id, added_by) VALUES ($1, {journey}, $2)"), &[group, user]).await;
            exec(pool, "INSERT INTO custom_line_group_grants (group_id, line_id, granted_by) VALUES ($1, 'cl-' || $2, $2)", &[group, user]).await;
        }
        // The user follows a journey `other` shared into the group they
        // joined (DS-146).
        exec(
            pool,
            "INSERT INTO journeys (user_id, custom_name) VALUES ($1, 'Their trip')",
            &[other],
        )
        .await;
        let theirs = format!("(SELECT id FROM journeys WHERE user_id = '{other}' LIMIT 1)");
        exec(pool, &format!("INSERT INTO group_journeys (group_id, journey_id, added_by) VALUES ($1, {theirs}, $2)"), &[&joined, other]).await;
        exec(pool, &format!("INSERT INTO journey_follows (user_id, journey_id, group_id) VALUES ($1, {theirs}, $2)"), &[user, &joined]).await;
    }

    /// Every (table, column) with a foreign key to users(id), from the
    /// live catalog -- so a table added later is checked automatically.
    async fn users_fk_columns(pool: &PgPool) -> Vec<(String, String)> {
        sqlx::query_as(
            "SELECT c.conrelid::regclass::text, a.attname::text \
             FROM pg_constraint c \
             JOIN pg_attribute a ON a.attrelid = c.conrelid AND a.attnum = ANY (c.conkey) \
             WHERE c.contype = 'f' AND c.confrelid = 'users'::regclass \
             ORDER BY 1, 2",
        )
        .fetch_all(pool)
        .await
        .expect("list users FKs")
    }

    #[tokio::test]
    #[ignore = "requires a live database; run with `cargo test -p api -- --ignored --test-threads=1`"]
    async fn every_users_fk_table_is_exported() {
        let pool = connect().await;
        let mut tables: Vec<String> = users_fk_columns(&pool)
            .await
            .into_iter()
            .map(|(table, _)| table)
            .collect();
        // Sort in Rust: the query's ORDER BY uses the database collation,
        // which orders e.g. "groups"/"group_trains" differently from byte order.
        tables.sort();
        tables.dedup();
        let mut expected: Vec<String> = USER_KEYED_TABLES.iter().map(ToString::to_string).collect();
        expected.sort();
        assert_eq!(
            tables, expected,
            "USER_KEYED_TABLES (and export_account, delete_account and \
             docs/personal-data-retention.md) must cover exactly the tables with a FK to users(id)"
        );
    }

    #[tokio::test]
    #[ignore = "requires a live database; run with `cargo test -p api -- --ignored --test-threads=1`"]
    async fn deleting_a_user_who_used_every_feature_leaves_no_rows_referencing_them() {
        let pool = connect().await;
        let (user, other) = ("acct-del-user", "acct-del-other");
        cleanup(&pool, "acct-del-").await;
        seed_every_feature(&pool, user, other).await;
        // The calendar feed link, whose `resource_id` is the user's id.
        sqlx::query(
            "INSERT INTO unlisted_links (token_hash, resource_type, resource_id, created_by) \
             VALUES ('cal-' || $1, 'calendar_feed', $1, $1)",
        )
        .bind(user)
        .execute(&pool)
        .await
        .unwrap();

        // Sanity: the seed really did touch every users(id) FK column.
        let fk_columns = users_fk_columns(&pool).await;
        for (table, column) in &fk_columns {
            let n = scalar_i64(
                &pool,
                &format!("SELECT COUNT(*) FROM {table} WHERE {column} = $1"),
                &[user],
            )
            .await;
            assert!(n > 0, "seed left {table}.{column} empty for the user");
        }
        let journey_ids: Vec<i64> =
            sqlx::query_scalar("SELECT id FROM journeys WHERE user_id = $1")
                .bind(user)
                .fetch_all(&pool)
                .await
                .unwrap();

        let outcome = delete_account(&pool, user)
            .await
            .expect("delete succeeds")
            .expect("user existed");
        assert_eq!(
            outcome,
            AccountDeletion {
                groups_left: 2,
                groups_transferred: 1,
                groups_deleted: 1,
            }
        );

        for (table, column) in &fk_columns {
            let n = scalar_i64(
                &pool,
                &format!("SELECT COUNT(*) FROM {table} WHERE {column} = $1"),
                &[user],
            )
            .await;
            assert_eq!(n, 0, "{table}.{column} still references the deleted user");
        }
        assert_eq!(
            scalar_i64(&pool, "SELECT COUNT(*) FROM users WHERE id = $1", &[user]).await,
            0
        );
        // Every credential went with the account: the sessions, personal
        // tokens, delegated grants, push subscriptions, webhooks, group
        // invite links and the calendar feed link.
        for (table, column) in [
            ("sessions", "user_id"),
            ("personal_api_tokens", "user_id"),
            ("delegated_grants", "user_id"),
            ("push_subscriptions", "user_id"),
            ("webhook_destinations", "user_id"),
            ("group_invite_links", "created_by"),
            ("unlisted_links", "created_by"),
            ("unlisted_links", "resource_id"),
        ] {
            let n = scalar_i64(
                &pool,
                &format!("SELECT COUNT(*) FROM {table} WHERE {column} = $1"),
                &[user],
            )
            .await;
            assert_eq!(n, 0, "{table}.{column} survived the deletion");
        }
        // The leg's copy of its train went with its leg.
        assert_eq!(
            scalar_i64(
                &pool,
                "SELECT COUNT(*) FROM journey_legs WHERE final_train_uid = 'SNAP-' || $1",
                &[user],
            )
            .await,
            0,
            "a leg snapshot survived the deletion"
        );
        // Child tables with no users FK went with their parents.
        for (sql, what) in [
            (
                "SELECT COUNT(*) FROM journey_legs WHERE journey_id = ANY($1)",
                "journey_legs",
            ),
            (
                "SELECT COUNT(*) FROM unlisted_links WHERE resource_type = 'journey' AND resource_id = ANY($1::bigint[]::text[])",
                "journey share links",
            ),
        ] {
            let n: i64 = sqlx::query_scalar(sql)
                .bind(&journey_ids)
                .fetch_one(&pool)
                .await
                .unwrap();
            assert_eq!(n, 0, "{what} survived");
        }
        let orphan_template_legs = scalar_i64(
            &pool,
            "SELECT COUNT(*) FROM journey_template_legs l \
             WHERE NOT EXISTS (SELECT 1 FROM journey_templates t WHERE t.id = l.template_id)",
            &[],
        )
        .await;
        assert_eq!(orphan_template_legs, 0);

        // The shared group carries on under the other member, now owner.
        let shared = format!("{user}-g-shared");
        let role: String = sqlx::query_scalar(
            "SELECT role FROM group_members WHERE group_id = $1 AND user_id = $2",
        )
        .bind(&shared)
        .bind(other)
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(role, "owner");
        let created_by: Option<String> =
            sqlx::query_scalar("SELECT created_by FROM groups WHERE id = $1")
                .bind(&shared)
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(created_by, None);
        // The group only the user was in is gone; the other user's group stays.
        let alone = format!("{user}-g-alone");
        let joined = format!("{user}-g-joined");
        assert_eq!(
            scalar_i64(
                &pool,
                "SELECT COUNT(*) FROM groups WHERE id = $1",
                &[&alone]
            )
            .await,
            0
        );
        assert_eq!(
            scalar_i64(
                &pool,
                "SELECT COUNT(*) FROM group_members WHERE group_id = $1",
                &[&joined]
            )
            .await,
            1
        );

        // Idempotent.
        assert!(delete_account(&pool, user).await.unwrap().is_none());
        cleanup(&pool, "acct-del-").await;
    }

    /// A transaction that holds the user's journey and then needs their row
    /// deadlocks with the deletion. Postgres stops the deletion, which began
    /// to wait first; it runs again and counts each group once.
    #[tokio::test]
    #[ignore = "requires a live database; run with `cargo test -p api -- --ignored --test-threads=1`"]
    async fn a_deletion_stopped_by_a_deadlock_runs_once_more() {
        let pool = connect().await;
        let (user, other) = ("acct-del-user", "acct-del-other");
        cleanup(&pool, "acct-del-").await;
        seed_every_feature(&pool, user, other).await;

        let mut tx = pool.begin().await.unwrap();
        sqlx::query("SELECT id FROM journeys WHERE user_id = $1 FOR UPDATE")
            .bind(user)
            .execute(&mut *tx)
            .await
            .unwrap();
        let (deleted, ()) = tokio::join!(delete_account(&pool, user), async {
            crate::test_support::wait_for_lock_waiters(&pool, 1).await;
            // Postgres looks for a deadlock when a wait is a second old, and
            // stops the one that looks: well before this one's turn.
            tokio::time::sleep(std::time::Duration::from_millis(500)).await;
            assert!(
                hold_account(&mut tx, user)
                    .await
                    .expect("the deletion gives way")
            );
            tx.commit().await.unwrap();
        });
        assert_eq!(
            deleted.expect("the second run deletes the account"),
            Some(AccountDeletion {
                groups_left: 2,
                groups_transferred: 1,
                groups_deleted: 1,
            })
        );
        assert!(delete_account(&pool, user).await.unwrap().is_none());
        cleanup(&pool, "acct-del-").await;
    }

    #[tokio::test]
    #[ignore = "requires a live database; run with `cargo test -p api -- --ignored --test-threads=1`"]
    async fn export_contains_every_category() {
        let pool = connect().await;
        let (user, other) = ("acct-exp-user", "acct-exp-other");
        cleanup(&pool, "acct-exp-").await;
        seed_every_feature(&pool, user, other).await;

        let export = export_account(&pool, user)
            .await
            .expect("export succeeds")
            .expect("user exists");
        let json = serde_json::to_value(&export).unwrap();
        let object = json.as_object().unwrap();

        assert_eq!(json["account"]["id"], user);
        for key in [
            "sessions",
            "pushSubscriptions",
            "pinnedLines",
            "pinnedStations",
            "pinnedOperators",
            "customLines",
            "customLineGroupGrants",
            "trackedTrains",
            "tickets",
            "journeys",
            "journeyTemplates",
            "timeAway",
            "groupMemberships",
            "groupSharedTrains",
            "groupSharedJourneys",
            "journeyFollows",
            "shareLinks",
            "groupInviteLinks",
            "connectedApps",
            "connectedAppConfirmations",
            "connectedAppDeletions",
            "recentlyDeletedJourneys",
            "journeySaveKeys",
        ] {
            let rows = object[key]
                .as_array()
                .unwrap_or_else(|| panic!("{key} is not an array"));
            assert!(!rows.is_empty(), "export category {key} is empty");
        }
        for key in [
            "trains",
            "lines",
            "journeyLegs",
            "leaveBy",
            "morningSummaries",
        ] {
            assert!(
                !json["notificationState"][key]
                    .as_array()
                    .unwrap()
                    .is_empty(),
                "notificationState.{key} is empty"
            );
        }
        assert_eq!(json["tickets"].as_array().unwrap().len(), 2);
        assert_eq!(json["groupMemberships"].as_array().unwrap().len(), 3);
        assert_eq!(json["journeys"][0]["legs"].as_array().unwrap().len(), 1);
        // The leg's copy of its train is exported with the leg.
        let exported_leg = &json["journeys"][0]["legs"][0];
        assert_eq!(exported_leg["final_train_uid"], "SNAP-acct-exp-user");
        assert_eq!(
            exported_leg["final_snapshot"]["trainUid"],
            "SNAP-acct-exp-user"
        );
        assert!(exported_leg["final_snapshot_at"].is_string());
        assert_eq!(
            json["journeyTemplates"][0]["legs"]
                .as_array()
                .unwrap()
                .len(),
            1
        );
        assert_eq!(
            json["journeyTemplates"][0]["skipped_dates"]
                .as_array()
                .unwrap()
                .len(),
            1
        );
        assert_eq!(
            json["journeyTemplates"][0]["extra_dates"]
                .as_array()
                .unwrap()
                .len(),
            1
        );

        // A break, a regular journey, a deleted-journey record, a personal
        // token, a webhook destination and a time-away period carry the
        // opaque id the api serves them by (DS-534), beside their numeric
        // ids.
        for (key, prefix) in [
            ("journeyBreaks", "b_"),
            ("journeyTemplates", "r_"),
            ("connectedAppDeletions", "x_"),
            ("recentlyDeletedJourneys", "x_"),
            ("personalApiTokens", "k_"),
            ("webhookDestinations", "w_"),
            ("timeAway", "a_"),
        ] {
            let rows = json[key].as_array().unwrap();
            assert!(!rows.is_empty(), "{key} has a row");
            for row in rows {
                let public_id = row["public_id"].as_str().unwrap();
                assert!(public_id.starts_with(prefix), "{key}: {public_id}");
                assert_eq!(public_id.len(), 34, "{key}: {public_id}");
                assert!(row["id"].is_i64(), "{key}: the numeric id stays");
            }
        }

        // Credentials are left out; other users' data is not included.
        let text = json.to_string();
        for secret in [
            "sess-acct-exp-user",
            "tok-acct-exp-user",
            "inv-acct-exp-user",
        ] {
            assert!(!text.contains(secret), "export leaked {secret}");
        }
        assert!(json["sessions"][0].get("id").is_none());
        assert!(json["pushSubscriptions"][0].get("auth").is_none());
        assert!(json["pushSubscriptions"][0].get("p256dh").is_none());
        assert!(
            !text.contains("Name acct-exp-other"),
            "export leaked another member's name"
        );

        assert!(
            export_account(&pool, "acct-exp-nobody")
                .await
                .unwrap()
                .is_none()
        );
        cleanup(&pool, "acct-exp-").await;
    }
}
