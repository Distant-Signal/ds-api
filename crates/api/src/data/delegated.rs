//! The delegated-access tables (migration `20261015010000`): grants, the
//! consent page's confirmation tokens, the record of delegated deletes and
//! the hourly sweep. See `crate::auth::delegated` and
//! docs/superpowers/specs/2026-10-14-ds-mcp-delegated-access-design.md §5.3.

use anyhow::Result;
use chrono::{DateTime, Utc};
use serde::Serialize;
use sqlx::PgPool;

use crate::unavailable::RowBusy;

/// How long the consent page's confirmation token lives (§5.3).
pub const CONFIRMATION_TTL_MINUTES: i64 = 10;
/// How long a `delegated_deletions` row is kept (§5.5a).
pub const DELETION_RETENTION_DAYS: i64 = 30;
/// The default for how long a revoked grant row is kept, as the record of
/// when and why the access ended (§5.11), before the sweep deletes it:
/// `DELEGATED_REVOKED_GRANT_RETENTION_DAYS`
/// (`crate::auth::delegated::DelegatedSettings`).
pub const DEFAULT_REVOKED_GRANT_RETENTION_DAYS: i64 = 365;
/// How long an `Idempotency-Key` is remembered (§5.8).
pub const IDEMPOTENCY_RETENTION_HOURS: i64 = 24;
/// How long the "an app was connected" banner shows (§5.3).
pub const NEW_GRANT_NOTICE_DAYS: i64 = 7;

/// Why a grant ended (`delegated_grants.revoked_reason`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RevokeReason {
    /// Disconnect on the Connected apps page.
    User,
    /// `POST /public/admin/users/revoke-sessions`.
    Admin,
    /// Authentik back-channel logout on the `distant-signal` provider (D-7
    /// path 1).
    Backchannel,
    /// `POST /delegated-grants/revoke` from the client's service identity
    /// (D-7 path 2).
    ClientLogout,
    /// 90 days unused (D-6).
    Inactive,
    /// A new consent replaced it.
    Replaced,
}

impl RevokeReason {
    pub fn as_str(self) -> &'static str {
        match self {
            RevokeReason::User => "user",
            RevokeReason::Admin => "admin",
            RevokeReason::Backchannel => "backchannel",
            RevokeReason::ClientLogout => "client_logout",
            RevokeReason::Inactive => "inactive",
            RevokeReason::Replaced => "replaced",
        }
    }
}

/// What the extractor needs to decide a delegated request.
#[derive(Debug, Clone, sqlx::FromRow)]
pub struct ActiveGrant {
    pub id: i64,
    pub scopes: Vec<String>,
    pub created_at: DateTime<Utc>,
    pub not_before: DateTime<Utc>,
    pub last_used_at: Option<DateTime<Utc>>,
    pub sessions_invalidated_at: Option<DateTime<Utc>>,
}

/// The active grant `user_id` holds for `client`, with the user's
/// `sessions_invalidated_at`. `None` for no grant, or no such user.
pub async fn active_grant(
    pool: &PgPool,
    user_id: &str,
    client: &str,
) -> Result<Option<ActiveGrant>> {
    Ok(sqlx::query_as::<_, ActiveGrant>(
        "SELECT g.id, g.scopes, g.created_at, g.not_before, g.last_used_at, \
                u.sessions_invalidated_at \
         FROM delegated_grants g JOIN users u ON u.id = g.user_id \
         WHERE g.user_id = $1 AND g.client = $2 AND g.revoked_at IS NULL",
    )
    .bind(user_id)
    .bind(client)
    .fetch_optional(pool)
    .await?)
}

/// What [`latest_grant_state`] found.
#[derive(Debug, Clone, PartialEq, Eq, sqlx::FromRow)]
pub struct LatestGrantState {
    /// Whether a `users` row has this id.
    pub has_account: bool,
    /// The newest grant row for the user and client, active or not.
    pub grant_id: Option<i64>,
    /// Its `revoked_reason` (`None` for an active row or one with no reason).
    pub revoked_reason: Option<String>,
}

impl LatestGrantState {
    /// The reason a delegated request with no active grant is refused, for
    /// the error body's `reason`. `None` when nothing safe can be said (a
    /// `replaced` row, which means a newer one exists, or an unknown reason).
    pub fn deny_reason(&self) -> Option<crate::auth::delegated::DenyReason> {
        use crate::auth::delegated::DenyReason;
        if !self.has_account {
            return Some(DenyReason::NoAccount);
        }
        match (&self.grant_id, &self.revoked_reason) {
            (None, _) => Some(DenyReason::NeverGranted),
            (Some(_), Some(reason)) => DenyReason::for_revoked(reason),
            (Some(_), None) => None,
        }
    }
}

/// Why `user_id` has no active grant for `client`: whether the account
/// exists and how the newest grant row (revoked ones included, until the
/// sweep deletes them) ended. Read-only; for the error body of a request
/// whose token already verified.
pub async fn latest_grant_state(
    pool: &PgPool,
    user_id: &str,
    client: &str,
) -> Result<LatestGrantState> {
    Ok(sqlx::query_as::<_, LatestGrantState>(
        "SELECT EXISTS (SELECT 1 FROM users WHERE id = $1) AS has_account, \
                g.id AS grant_id, g.revoked_reason \
         FROM (SELECT 1) AS one \
         LEFT JOIN LATERAL ( \
             SELECT id, revoked_reason FROM delegated_grants \
             WHERE user_id = $1 AND client = $2 \
             ORDER BY created_at DESC, id DESC LIMIT 1 \
         ) g ON true",
    )
    .bind(user_id)
    .bind(client)
    .fetch_one(pool)
    .await?)
}

/// Records a use, at most once a minute per grant (§5.7 step 5).
pub async fn touch_grant(pool: &PgPool, grant_id: i64) -> Result<()> {
    sqlx::query(
        "UPDATE delegated_grants SET last_used_at = now() \
         WHERE id = $1 AND revoked_at IS NULL \
           AND (last_used_at IS NULL OR last_used_at < now() - INTERVAL '1 minute')",
    )
    .bind(grant_id)
    .execute(pool)
    .await?;
    Ok(())
}

/// Revokes one grant, if still active.
pub async fn revoke_grant(pool: &PgPool, grant_id: i64, reason: RevokeReason) -> Result<bool> {
    let result = sqlx::query(
        "UPDATE delegated_grants SET revoked_at = now(), revoked_reason = $2 \
         WHERE id = $1 AND revoked_at IS NULL",
    )
    .bind(grant_id)
    .bind(reason.as_str())
    .execute(pool)
    .await?;
    Ok(result.rows_affected() > 0)
}

/// Revokes `user_id`'s active grants: for one client, or for every client
/// when `client` is `None`. Returns how many it revoked.
pub async fn revoke_grants_for_user<'c, E>(
    executor: E,
    user_id: &str,
    client: Option<&str>,
    reason: RevokeReason,
) -> Result<u64>
where
    E: sqlx::PgExecutor<'c>,
{
    let result = sqlx::query(
        "UPDATE delegated_grants SET revoked_at = now(), revoked_reason = $3 \
         WHERE user_id = $1 AND ($2::text IS NULL OR client = $2) AND revoked_at IS NULL",
    )
    .bind(user_id)
    .bind(client)
    .bind(reason.as_str())
    .execute(executor)
    .await?;
    Ok(result.rows_affected())
}

/// A grant as the Connected apps page and the account export show it.
#[derive(Debug, Clone, sqlx::FromRow, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct GrantRow {
    pub id: i64,
    pub client: String,
    pub client_display_name: String,
    pub scopes: Vec<String>,
    pub created_at: DateTime<Utc>,
    pub last_used_at: Option<DateTime<Utc>>,
}

/// `user_id`'s active grants, newest first.
pub async fn list_active_grants(pool: &PgPool, user_id: &str) -> Result<Vec<GrantRow>> {
    Ok(sqlx::query_as::<_, GrantRow>(
        "SELECT id, client, client_display_name, scopes, created_at, last_used_at \
         FROM delegated_grants WHERE user_id = $1 AND revoked_at IS NULL \
         ORDER BY created_at DESC, id DESC",
    )
    .bind(user_id)
    .fetch_all(pool)
    .await?)
}

/// The newest active grant made in the last [`NEW_GRANT_NOTICE_DAYS`], for
/// the banner.
pub async fn recent_grant(pool: &PgPool, user_id: &str) -> Result<Option<GrantRow>> {
    Ok(sqlx::query_as::<_, GrantRow>(
        "SELECT id, client, client_display_name, scopes, created_at, last_used_at \
         FROM delegated_grants \
         WHERE user_id = $1 AND revoked_at IS NULL \
           AND created_at > now() - make_interval(days => $2) \
         ORDER BY created_at DESC, id DESC LIMIT 1",
    )
    .bind(user_id)
    .bind(i32::try_from(NEW_GRANT_NOTICE_DAYS)?)
    .fetch_optional(pool)
    .await?)
}

/// Issues the consent page's single-use confirmation token for this
/// session and client, replacing any earlier one. Returns the raw token
/// (sent to the page, stored only hashed) and its expiry.
pub async fn issue_confirmation(
    pool: &PgPool,
    session_id: &str,
    user_id: &str,
    client: &str,
) -> Result<(String, DateTime<Utc>)> {
    let token = crate::auth::generate_session_token();
    let mut tx = pool.begin().await?;
    sqlx::query("DELETE FROM delegated_grant_confirmations WHERE session_id = $1 AND client = $2")
        .bind(session_id)
        .bind(client)
        .execute(&mut *tx)
        .await?;
    let expires_at: DateTime<Utc> = sqlx::query_scalar(
        "INSERT INTO delegated_grant_confirmations \
             (token_hash, session_id, user_id, client, expires_at) \
         VALUES ($1, $2, $3, $4, now() + make_interval(mins => $5)) RETURNING expires_at",
    )
    .bind(crate::auth::hash_session_token(&token))
    .bind(session_id)
    .bind(user_id)
    .bind(client)
    .bind(i32::try_from(CONFIRMATION_TTL_MINUTES)?)
    .fetch_one(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok((token, expires_at))
}

/// What [`create_grant`] did.
#[derive(Debug)]
pub enum CreateGrantOutcome {
    Created(GrantRow),
    /// No matching, unexpired, unused confirmation token for this session
    /// and client: 403 `confirmation_required`.
    ConfirmationRequired,
}

/// Consumes the confirmation token, revokes any active grant for the
/// client (`replaced`) and records the new one, in one transaction. The
/// new row's `not_before` is now, so tokens minted before this consent are
/// refused.
pub async fn create_grant(
    pool: &PgPool,
    session_id: &str,
    user_id: &str,
    client: &str,
    client_display_name: &str,
    scopes: &[String],
    confirmation_token: &str,
) -> Result<CreateGrantOutcome> {
    let mut tx = pool.begin().await?;
    let consumed: Option<i32> = sqlx::query_scalar(
        "DELETE FROM delegated_grant_confirmations \
         WHERE token_hash = $1 AND session_id = $2 AND user_id = $3 AND client = $4 \
           AND expires_at > now() \
         RETURNING 1",
    )
    .bind(crate::auth::hash_session_token(confirmation_token))
    .bind(session_id)
    .bind(user_id)
    .bind(client)
    .fetch_optional(&mut *tx)
    .await?;
    if consumed.is_none() {
        tx.rollback().await?;
        return Ok(CreateGrantOutcome::ConfirmationRequired);
    }
    revoke_grants_for_user(&mut *tx, user_id, Some(client), RevokeReason::Replaced).await?;
    let grant = sqlx::query_as::<_, GrantRow>(
        "INSERT INTO delegated_grants (user_id, client, client_display_name, scopes) \
         VALUES ($1, $2, $3, $4) \
         RETURNING id, client, client_display_name, scopes, created_at, last_used_at",
    )
    .bind(user_id)
    .bind(client)
    .bind(client_display_name)
    .bind(scopes)
    .fetch_one(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(CreateGrantOutcome::Created(grant))
}

/// What [`claim_idempotency_key`] found.
#[derive(Debug, Clone, PartialEq)]
pub enum IdempotencyClaim {
    /// The key is new, older than 24 hours, or its answer names something
    /// since deleted: go ahead, and [`record_idempotent_response`] on the
    /// same transaction.
    Fresh,
    /// The same key and the same request: answer with this stored response.
    Replay(serde_json::Value),
    /// The same key with a different request: 409 `idempotency_conflict`.
    Conflict,
    /// The account was deleted since the request was authenticated: a 401,
    /// as its next request gets.
    NoAccount,
}

/// How long a claim or a peek waits for each row another request holds: far
/// longer than a save takes, and well within the five seconds a request
/// waits for a pooled connection, so that retries queued on one row don't
/// starve everyone else. Past it the error is a [`RowBusy`], a retryable
/// 503.
const WAIT_BRIEFLY: &str = "SET LOCAL lock_timeout = '2s'";

/// Claims `(user_id, key)` on the caller's transaction (spec 2026-10-14
/// §5.8). The row is inserted now and its response filled in by
/// [`record_idempotent_response`] before the same transaction commits, so a
/// concurrent request with the same key waits on the insert and then sees
/// the finished response; a rolled-back attempt leaves no key behind.
///
/// A key whose answer no longer stands ([`Standing`]) counts as unused,
/// whatever it was sent with, and is taken over for this request. The key's
/// row is locked first, so of two retries that find that, the second waits
/// and gets the first one's answer. Unless the claim is `Fresh` the
/// transaction holds rows for nothing: roll it back before answering,
/// rather than drop it (sqlx rolls back a dropped one later, on a task of
/// its own).
///
/// Locks, in order: the user, the key, then what the answer names. The
/// user's comes first because account deletion holds that row while it
/// deletes the others, and a save needs it anyway for its foreign keys.
///
/// # Errors
///
/// [`RowBusy`] when another request holds one of them for too long.
pub async fn claim_idempotency_key(
    tx: &mut sqlx::PgConnection,
    user_id: &str,
    key: &str,
    request_hash: &str,
) -> Result<IdempotencyClaim> {
    sqlx::query(WAIT_BRIEFLY).execute(&mut *tx).await?;
    let claim = claim(&mut *tx, user_id, key, request_hash)
        .await
        .map_err(RowBusy::or_other)?;
    // The write itself waits as long as it always has.
    sqlx::query("SET LOCAL lock_timeout TO DEFAULT")
        .execute(&mut *tx)
        .await?;
    Ok(claim)
}

async fn claim(
    tx: &mut sqlx::PgConnection,
    user_id: &str,
    key: &str,
    request_hash: &str,
) -> Result<IdempotencyClaim> {
    if !lock_user(&mut *tx, user_id).await? {
        return Ok(IdempotencyClaim::NoAccount);
    }
    sqlx::query(
        "DELETE FROM journey_idempotency_keys \
         WHERE user_id = $1 AND idempotency_key = $2 \
           AND created_at < now() - make_interval(hours => $3)",
    )
    .bind(user_id)
    .bind(key)
    .bind(i32::try_from(IDEMPOTENCY_RETENTION_HOURS)?)
    .execute(&mut *tx)
    .await?;
    let inserted: Option<i32> = sqlx::query_scalar(
        "INSERT INTO journey_idempotency_keys (user_id, idempotency_key, request_hash) \
         VALUES ($1, $2, $3) ON CONFLICT (user_id, idempotency_key) DO NOTHING RETURNING 1",
    )
    .bind(user_id)
    .bind(key)
    .bind(request_hash)
    .fetch_optional(&mut *tx)
    .await?;
    if inserted.is_some() {
        return Ok(IdempotencyClaim::Fresh);
    }
    let existing: Option<(String, Option<serde_json::Value>)> = sqlx::query_as(
        "SELECT request_hash, response FROM journey_idempotency_keys \
         WHERE user_id = $1 AND idempotency_key = $2 FOR UPDATE",
    )
    .bind(user_id)
    .bind(key)
    .fetch_optional(&mut *tx)
    .await?;
    // No response is unreachable while claim and response commit together.
    let Some((hash, Some(response))) = existing else {
        return Ok(IdempotencyClaim::Conflict);
    };
    let standing = standing(&mut *tx, user_id, response).await?;
    // With only the return left, the old answer stays until this request's
    // own, for `kept_return`.
    let keeps_return = standing == Standing::OnlyReturn;
    let claim = standing.claim(hash == request_hash);
    if claim == IdempotencyClaim::Fresh {
        sqlx::query(
            "UPDATE journey_idempotency_keys \
             SET request_hash = $3, response = CASE WHEN $4 THEN response END, \
                 created_at = now() \
             WHERE user_id = $1 AND idempotency_key = $2",
        )
        .bind(user_id)
        .bind(key)
        .bind(request_hash)
        .bind(keeps_return)
        .execute(&mut *tx)
        .await?;
    }
    Ok(claim)
}

/// What is left of what a stored answer names.
#[derive(Debug, Clone, PartialEq)]
enum Standing {
    /// It is there and the user's. The answer, without a regular journey's
    /// return if only that is gone.
    There(serde_json::Value),
    /// Of a regular journey and its return, only the return.
    OnlyReturn,
    Gone,
}

impl Standing {
    /// What that makes of the key, for the same request or for another. A
    /// return on its own still belongs to the request that made it, which
    /// makes the other half again; any other request would leave it behind.
    fn claim(self, same_request: bool) -> IdempotencyClaim {
        match self {
            Self::There(_) | Self::OnlyReturn if !same_request => IdempotencyClaim::Conflict,
            Self::Gone | Self::OnlyReturn => IdempotencyClaim::Fresh,
            Self::There(answer) => IdempotencyClaim::Replay(answer),
        }
    }
}

/// Locks the user's row against account deletion, before anything of theirs
/// is locked: the deletion locks it first too, then the rest in an order of
/// its own. Whether it is there.
async fn lock_user(conn: &mut sqlx::PgConnection, user_id: &str) -> Result<bool> {
    let user: Option<i32> = sqlx::query_scalar("SELECT 1 FROM users WHERE id = $1 FOR KEY SHARE")
        .bind(user_id)
        .fetch_optional(conn)
        .await?;
    Ok(user.is_some())
}

/// Locks a journey against a delete: whether it is there and the user's.
async fn lock_journey(
    conn: &mut sqlx::PgConnection,
    journey_id: i64,
    user_id: &str,
) -> Result<bool> {
    let found: Option<i32> =
        sqlx::query_scalar("SELECT 1 FROM journeys WHERE id = $1 AND user_id = $2 FOR KEY SHARE")
            .bind(journey_id)
            .bind(user_id)
            .fetch_optional(conn)
            .await?;
    Ok(found.is_some())
}

/// Locks regular journeys against a delete, in id order as
/// `regular_journeys::lock_with_pair` does: those that are there and the
/// user's.
async fn lock_templates(
    conn: &mut sqlx::PgConnection,
    ids: &[i64],
    user_id: &str,
) -> Result<Vec<i64>> {
    Ok(sqlx::query_scalar(
        "SELECT id FROM journey_templates WHERE id = ANY($1) AND user_id = $2 \
         ORDER BY id FOR KEY SHARE",
    )
    .bind(ids)
    .bind(user_id)
    .fetch_all(conn)
    .await?)
}

async fn journey_of_leg(conn: &mut sqlx::PgConnection, leg_id: i64) -> Result<Option<i64>> {
    Ok(
        sqlx::query_scalar("SELECT journey_id FROM journey_legs WHERE id = $1")
            .bind(leg_id)
            .fetch_optional(conn)
            .await?,
    )
}

/// Whether the journey, leg or regular journey a stored answer names is
/// still there and `user_id`'s.
///
/// The rows are locked against a delete until the caller's transaction,
/// which holds the user's row ([`lock_user`]), ends. A delete already under
/// way is waited for, so what it deletes is never handed back.
async fn standing(
    conn: &mut sqlx::PgConnection,
    user_id: &str,
    mut response: serde_json::Value,
) -> Result<Standing> {
    let id_in = |field: &str| response.get(field).and_then(serde_json::Value::as_i64);
    let there = if let Some(journey) = id_in("journeyId") {
        lock_journey(&mut *conn, journey, user_id).await?
    } else if let Some(leg) = id_in("legId") {
        // Whatever deletes a leg locks its journey first, so with that lock
        // the second look is the last word.
        match journey_of_leg(&mut *conn, leg).await? {
            Some(journey) => {
                lock_journey(&mut *conn, journey, user_id).await?
                    && journey_of_leg(&mut *conn, leg).await?.is_some()
            }
            None => false,
        }
    } else if let Some(template) = id_in("templateId") {
        let back = id_in("returnTemplateId");
        let halves: Vec<i64> = std::iter::once(template).chain(back).collect();
        let left = lock_templates(&mut *conn, &halves, user_id).await?;
        let there = left.contains(&template);
        if let Some(back) = back {
            let back_there = left.contains(&back);
            if back_there && !there {
                return Ok(Standing::OnlyReturn);
            }
            if !back_there {
                response["returnTemplateId"] = serde_json::Value::Null;
                response["returnTemplatePublicId"] = serde_json::Value::Null;
            }
        }
        there
    } else {
        true
    };
    Ok(if there {
        Standing::There(response)
    } else {
        Standing::Gone
    })
}

/// The return journey that is left of a regular journey whose outbound half
/// was deleted, when the key just claimed on `tx` made both: what is made
/// now is only the outbound half.
pub async fn kept_return(
    tx: &mut sqlx::PgConnection,
    user_id: &str,
    key: &str,
) -> Result<Option<i64>> {
    let kept: Option<Option<i64>> = sqlx::query_scalar(
        "SELECT (response->>'returnTemplateId')::bigint FROM journey_idempotency_keys \
         WHERE user_id = $1 AND idempotency_key = $2",
    )
    .bind(user_id)
    .bind(key)
    .fetch_optional(tx)
    .await?;
    Ok(kept.flatten())
}

/// What [`claim_idempotency_key`] would find, without claiming the key or
/// waiting for a request still running: `Fresh` then, as for an unused one.
/// For a handler to answer a retry before its other checks; the claim, in
/// the write's transaction, still decides.
///
/// # Errors
///
/// [`RowBusy`] when another request holds what the answer names for too
/// long.
pub async fn peek_idempotency_key(
    pool: &PgPool,
    user_id: &str,
    key: &str,
    request_hash: &str,
) -> Result<IdempotencyClaim> {
    let existing: Option<(String, Option<serde_json::Value>)> = sqlx::query_as(
        "SELECT request_hash, response FROM journey_idempotency_keys \
         WHERE user_id = $1 AND idempotency_key = $2 \
           AND created_at >= now() - make_interval(hours => $3)",
    )
    .bind(user_id)
    .bind(key)
    .bind(i32::try_from(IDEMPOTENCY_RETENTION_HOURS)?)
    .fetch_optional(pool)
    .await?;
    let Some((hash, Some(response))) = existing else {
        return Ok(IdempotencyClaim::Fresh);
    };
    let mut tx = pool.begin().await?;
    sqlx::query(WAIT_BRIEFLY).execute(&mut *tx).await?;
    let claim = async {
        anyhow::Ok(if lock_user(&mut tx, user_id).await? {
            standing(&mut tx, user_id, response)
                .await?
                .claim(hash == request_hash)
        } else {
            IdempotencyClaim::NoAccount
        })
    }
    .await
    .map_err(RowBusy::or_other)?;
    tx.rollback().await?;
    Ok(claim)
}

/// Stores the response for a key [`claim_idempotency_key`] claimed.
pub async fn record_idempotent_response(
    tx: &mut sqlx::PgConnection,
    user_id: &str,
    key: &str,
    response: &serde_json::Value,
) -> Result<()> {
    sqlx::query(
        "UPDATE journey_idempotency_keys SET response = $3 \
         WHERE user_id = $1 AND idempotency_key = $2",
    )
    .bind(user_id)
    .bind(key)
    .bind(response)
    .execute(&mut *tx)
    .await?;
    Ok(())
}

/// What [`delete_journey_delegated`] did (spec 2026-10-14 §5.5a).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DelegatedDeleteOutcome {
    /// Deleted, and recorded in `delegated_deletions`.
    Deleted,
    /// Not the caller's, or not created by this client: 404 `not_found`.
    NotFound,
    /// Shared into a group or through an active link: 409 `journey_shared`.
    Shared,
    /// The user's delegated deletes in the last 24 hours reached the cap:
    /// 429 `daily_limit`, retry after this many seconds.
    DailyLimit { retry_after_secs: i64 },
}

/// A delegated delete under rules 1 to 4 of §5.5a, in one transaction: the
/// journey row is locked, ownership, `created_via` and "not shared" are
/// checked under that lock, the user's deletes in the last 24 hours are
/// counted (under a per-user advisory lock, so two concurrent deletes
/// cannot both pass the cap), and the delete runs exactly as
/// `journeys::delete_journey` does (template tombstone and the release of
/// its legs' trains included), with a
/// `delegated_deletions` row recording what went.
pub async fn delete_journey_delegated(
    pool: &PgPool,
    journey_id: i64,
    user_id: &str,
    client: &str,
    grant_id: i64,
    daily_limit: i64,
) -> Result<DelegatedDeleteOutcome> {
    let mut tx = pool.begin().await?;
    let row: Option<String> = sqlx::query_scalar(
        "SELECT created_via FROM journeys WHERE id = $1 AND user_id = $2 FOR UPDATE",
    )
    .bind(journey_id)
    .bind(user_id)
    .fetch_optional(&mut *tx)
    .await?;
    let Some(created_via) = row else {
        return Ok(DelegatedDeleteOutcome::NotFound);
    };
    if created_via != client {
        return Ok(DelegatedDeleteOutcome::NotFound);
    }
    let shared: bool = sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM group_journeys WHERE journey_id = $1) \
             OR EXISTS (SELECT 1 FROM unlisted_links \
                        WHERE resource_type = 'journey' AND resource_id = $1::text \
                          AND revoked_at IS NULL \
                          AND (expires_at IS NULL OR expires_at > now()))",
    )
    .bind(journey_id)
    .fetch_one(&mut *tx)
    .await?;
    if shared {
        return Ok(DelegatedDeleteOutcome::Shared);
    }
    sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended('delegated_delete:' || $1, 0))")
        .bind(user_id)
        .execute(&mut *tx)
        .await?;
    let (recent, oldest): (i64, Option<DateTime<Utc>>) = sqlx::query_as(
        "SELECT COUNT(*), MIN(deleted_at) FROM delegated_deletions \
         WHERE user_id = $1 AND client <> $2 AND deleted_at > now() - INTERVAL '24 hours'",
    )
    .bind(user_id)
    .bind(crate::data::recently_deleted::WEB)
    .fetch_one(&mut *tx)
    .await?;
    if recent >= daily_limit {
        let frees_at = oldest.map_or_else(Utc::now, |oldest| oldest + chrono::Duration::hours(24));
        let retry_after_secs = (frees_at - Utc::now()).num_seconds().max(1);
        return Ok(DelegatedDeleteOutcome::DailyLimit { retry_after_secs });
    }
    // The journey and its legs as "Save again" needs them, read under the
    // journey's lock, which every add-leg path takes first.
    let summary = crate::data::recently_deleted::journey_summary(&mut tx, journey_id)
        .await?
        .unwrap_or_else(|| serde_json::json!({ "customName": null, "legs": [] }));
    crate::data::journeys::record_template_occurrence_skips(&mut tx, journey_id).await?;
    crate::data::journeys::delete_journey_row_releasing_trains(&mut tx, journey_id, user_id, false)
        .await?;
    sqlx::query(
        "INSERT INTO delegated_deletions (user_id, client, grant_id, journey_id, summary) \
         VALUES ($1, $2, $3, $4, $5)",
    )
    .bind(user_id)
    .bind(client)
    .bind(grant_id)
    .bind(journey_id)
    .bind(&summary)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(DelegatedDeleteOutcome::Deleted)
}

/// A delegated delete, as the Connected apps page lists it.
#[derive(Debug, Clone, sqlx::FromRow, Serialize, ts_rs::TS)]
#[ts(rename = "ConnectedAppDeletion")]
#[serde(rename_all = "camelCase")]
pub struct DeletionRow {
    // Deprecated (DS-534): use `public_id`; withheld (0) once the numeric
    // ids are (`API_SERVE_NUMERIC_IDS`).
    pub id: i64,
    // `x_` and 32 hex digits (`delegated_deletions.public_id`).
    pub public_id: String,
    pub client: String,
    pub deleted_at: DateTime<Utc>,
    /// What the journey was, as [`delete_journey_delegated`] stored it.
    #[ts(as = "crate::ts_values::DeletedJourneySummary")]
    pub summary: serde_json::Value,
}

/// `user_id`'s delegated deletes of the last [`DELETION_RETENTION_DAYS`],
/// newest first. Not the user's own (`client` `web`, the Recently deleted
/// list's, `data::recently_deleted`).
pub async fn recent_deletions(pool: &PgPool, user_id: &str) -> Result<Vec<DeletionRow>> {
    Ok(sqlx::query_as::<_, DeletionRow>(
        "SELECT id, public_id, client, deleted_at, summary FROM delegated_deletions \
         WHERE user_id = $1 AND client <> $3 AND deleted_at > now() - make_interval(days => $2) \
         ORDER BY deleted_at DESC, id DESC LIMIT 200",
    )
    .bind(user_id)
    .bind(i32::try_from(DELETION_RETENTION_DAYS)?)
    .bind(crate::data::recently_deleted::WEB)
    .fetch_all(pool)
    .await?)
}

/// SQL for "this grant (table alias `alias`) has been unused for longer
/// than the idle limit": the same test as the auth path's
/// `now - last_use > GRANT_IDLE_DAYS` (`auth::delegated`), strictly older.
/// `now` and `days` are placeholders like `$1`. The hourly sweep revokes on
/// it and the inactive-account sweep (`data::retention`) reads its
/// negation, so neither can drift from the other.
pub fn grant_idle_sql(alias: &str, now: &str, days: &str) -> String {
    format!(
        "COALESCE({alias}.last_used_at, {alias}.created_at) < {now} - make_interval(days => {days})"
    )
}

/// SQL for "this grant can still be used": what the auth path needs of a
/// grant row, an unrevoked row ([`active_grant`]) that is not idle.
pub fn grant_live_sql(alias: &str, now: &str, days: &str) -> String {
    format!(
        "{alias}.revoked_at IS NULL AND NOT ({})",
        grant_idle_sql(alias, now, days)
    )
}

/// What one sweep did.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct SweepOutcome {
    pub inactive_grants: u64,
    pub revoked_grants_purged: u64,
    pub deletions_purged: u64,
    pub idempotency_keys_purged: u64,
    pub confirmations_purged: u64,
}

impl SweepOutcome {
    pub fn total(self) -> u64 {
        self.inactive_grants
            + self.revoked_grants_purged
            + self.deletions_purged
            + self.idempotency_keys_purged
            + self.confirmations_purged
    }
}

/// The hourly pass (§5.3, §5.5a): grants unused for `idle_days` are
/// revoked (`inactive`); grants revoked more than `revoked_retention_days`
/// ago, a connected app's `delegated_deletions` rows past 30 days, the
/// user's own (`client` `web`, `data::recently_deleted`) past
/// `web_deletion_retention_days`, expired idempotency keys and
/// confirmation tokens are deleted. Idempotent.
pub async fn sweep(
    pool: &PgPool,
    now: DateTime<Utc>,
    idle_days: i64,
    revoked_retention_days: i64,
    web_deletion_retention_days: i64,
) -> Result<SweepOutcome> {
    let inactive_grants = sqlx::query(&format!(
        "UPDATE delegated_grants g SET revoked_at = $1, revoked_reason = 'inactive' \
         WHERE g.revoked_at IS NULL AND {}",
        grant_idle_sql("g", "$1", "$2")
    ))
    .bind(now)
    .bind(i32::try_from(idle_days)?)
    .execute(pool)
    .await?
    .rows_affected();
    let revoked_grants_purged = sqlx::query(
        "DELETE FROM delegated_grants \
         WHERE revoked_at IS NOT NULL AND revoked_at < $1 - make_interval(days => $2)",
    )
    .bind(now)
    .bind(i32::try_from(revoked_retention_days)?)
    .execute(pool)
    .await?
    .rows_affected();
    let deletions_purged = sqlx::query(
        "DELETE FROM delegated_deletions \
         WHERE deleted_at < $1 - make_interval(days => \
             CASE WHEN client = $4 THEN $3 ELSE $2 END)",
    )
    .bind(now)
    .bind(i32::try_from(DELETION_RETENTION_DAYS)?)
    .bind(i32::try_from(web_deletion_retention_days)?)
    .bind(crate::data::recently_deleted::WEB)
    .execute(pool)
    .await?
    .rows_affected();
    let idempotency_keys_purged = sqlx::query(
        "DELETE FROM journey_idempotency_keys WHERE created_at < $1 - make_interval(hours => $2)",
    )
    .bind(now)
    .bind(i32::try_from(IDEMPOTENCY_RETENTION_HOURS)?)
    .execute(pool)
    .await?
    .rows_affected();
    let confirmations_purged =
        sqlx::query("DELETE FROM delegated_grant_confirmations WHERE expires_at < $1")
            .bind(now)
            .execute(pool)
            .await?
            .rows_affected();
    Ok(SweepOutcome {
        inactive_grants,
        revoked_grants_purged,
        deletions_purged,
        idempotency_keys_purged,
        confirmations_purged,
    })
}

/// [`sweep`] with [`crate::auth::delegated::GRANT_IDLE_DAYS`], logged, and
/// the `delegated_grants_active` gauge refreshed. Shared by the api's
/// hourly loop and the `maintenance` binary. `None` when the sweep failed
/// (already logged), for the binary's exit status.
pub async fn run_sweep(
    pool: &PgPool,
    now: DateTime<Utc>,
    revoked_retention_days: i64,
    web_deletion_retention_days: i64,
) -> Option<SweepOutcome> {
    let outcome = match sweep(
        pool,
        now,
        crate::auth::delegated::GRANT_IDLE_DAYS,
        revoked_retention_days,
        web_deletion_retention_days,
    )
    .await
    {
        Ok(outcome) => outcome,
        Err(err) => {
            tracing::error!(error = ?err, "delegated-access sweep failed; will retry next interval");
            return None;
        }
    };
    if outcome.inactive_grants > 0 {
        tracing::warn!(
            audit = true,
            event = "delegated_grant_revoked",
            reason = RevokeReason::Inactive.as_str(),
            count = outcome.inactive_grants,
            "grants unused for 90 days were revoked"
        );
    }
    if outcome.total() > 0 {
        tracing::info!(?outcome, "delegated-access sweep pruned expired rows");
    }
    match active_grants_by_client(pool).await {
        Ok(rows) => {
            for (client, count) in rows {
                #[expect(
                    clippy::cast_precision_loss,
                    reason = "a grant count is far below 2^52"
                )]
                metrics::gauge!(
                    ds_runtime::metrics::metric_name("api_delegated_grants_active"),
                    "client" => client
                )
                .set(count as f64);
            }
        }
        Err(err) => tracing::warn!(error = ?err, "could not count active grants"),
    }
    Some(outcome)
}

/// Active grants per client, for `distant_signal_api_delegated_grants_active`.
pub async fn active_grants_by_client(pool: &PgPool) -> Result<Vec<(String, i64)>> {
    Ok(sqlx::query_as(
        "SELECT client, COUNT(*) FROM delegated_grants WHERE revoked_at IS NULL GROUP BY client",
    )
    .fetch_all(pool)
    .await?)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reasons_match_the_check_constraint() {
        let migration = ds_store::migrate::migration_sql(20_261_015_010_000);
        for reason in [
            RevokeReason::User,
            RevokeReason::Admin,
            RevokeReason::Backchannel,
            RevokeReason::ClientLogout,
            RevokeReason::Inactive,
            RevokeReason::Replaced,
        ] {
            assert!(
                migration.contains(&format!("'{}'", reason.as_str())),
                "{} is not allowed by delegated_grants.revoked_reason's CHECK",
                reason.as_str()
            );
        }
    }

    fn state(has_account: bool, grant_id: Option<i64>, reason: Option<&str>) -> LatestGrantState {
        LatestGrantState {
            has_account,
            grant_id,
            revoked_reason: reason.map(str::to_string),
        }
    }

    #[test]
    fn every_way_a_grant_ends_maps_to_a_stable_reason() {
        let cases = [
            ("user", "revoked_by_user"),
            ("admin", "revoked_by_admin"),
            ("backchannel", "revoked_by_backchannel_logout"),
            ("client_logout", "revoked_by_client_logout"),
            ("inactive", "revoked_inactive"),
            ("client_disabled", "revoked_client_disabled"),
        ];
        for (stored, expected) in cases {
            assert_eq!(
                state(true, Some(1), Some(stored))
                    .deny_reason()
                    .map(crate::auth::delegated::DenyReason::as_str),
                Some(expected),
                "{stored}"
            );
        }
        let none = |state: LatestGrantState| {
            state
                .deny_reason()
                .map(crate::auth::delegated::DenyReason::as_str)
        };
        assert_eq!(none(state(false, None, None)), Some("no_account"));
        assert_eq!(
            none(state(false, Some(1), Some("user"))),
            Some("no_account")
        );
        assert_eq!(none(state(true, None, None)), Some("never_granted"));
        // A newer grant exists (a race) or an unknown value: no reason.
        assert_eq!(none(state(true, Some(1), Some("replaced"))), None);
        assert_eq!(none(state(true, Some(1), Some("future"))), None);
        assert_eq!(none(state(true, Some(1), None)), None);
    }
}
