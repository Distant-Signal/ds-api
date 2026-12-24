//! CRUD + permissions for shared groups (`groups`, `group_members`,
//! `group_trains`, `group_invite_links`). See
//! docs/superpowers/specs/2026-09-11-shared-groups-design.md.

use anyhow::Result;
use chrono::{DateTime, Utc};
use serde::Serialize;
use sqlx::PgPool;

use crate::data::users;

/// The three-tier role stored in `group_members.role` -- see the design
/// doc's §2.1 for why there are three tiers, not two: the creator is a
/// PERMANENT `owner`, distinct from a promotable `admin`, so an `admin`
/// can never remove/demote/act on the `owner` row itself.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, ts_rs::TS)]
#[serde(rename_all = "lowercase")]
pub enum GroupRole {
    Owner,
    Admin,
    Member,
}

impl GroupRole {
    fn from_db(raw: &str) -> Self {
        match raw {
            "owner" => GroupRole::Owner,
            "admin" => GroupRole::Admin,
            _ => GroupRole::Member,
        }
    }

    /// `admin`/`owner` share every day-to-day management power (§3):
    /// invite-link management, member removal, renaming.
    pub fn can_manage(self) -> bool {
        matches!(self, GroupRole::Owner | GroupRole::Admin)
    }

    /// Promoting a member to `admin`, demoting an `admin` back to a plain
    /// member, and deleting the group outright are the actions reserved
    /// for `owner` alone (§3 for the first and last; demotion is the
    /// reverse of promotion and inherits the same gate -- see
    /// `data::groups::demote_to_member`).
    pub fn is_owner(self) -> bool {
        matches!(self, GroupRole::Owner)
    }
}

#[cfg(test)]
mod role_tests {
    use super::*;

    #[test]
    fn owner_and_admin_can_manage_but_member_cannot() {
        assert!(GroupRole::Owner.can_manage());
        assert!(GroupRole::Admin.can_manage());
        assert!(!GroupRole::Member.can_manage());
    }

    #[test]
    fn only_owner_is_owner() {
        assert!(GroupRole::Owner.is_owner());
        assert!(!GroupRole::Admin.is_owner());
        assert!(!GroupRole::Member.is_owner());
    }

    #[test]
    fn from_db_maps_every_known_value_and_defaults_unknown_to_member() {
        assert_eq!(GroupRole::from_db("owner"), GroupRole::Owner);
        assert_eq!(GroupRole::from_db("admin"), GroupRole::Admin);
        assert_eq!(GroupRole::from_db("member"), GroupRole::Member);
        // The DB's own CHECK constraint (migration Task 1) already rejects
        // anything else at write time; this defends read-side decoding
        // against a value this crate didn't write (a manual DB edit, a
        // future migration bug) rather than panicking on it.
        assert_eq!(GroupRole::from_db("something-else"), GroupRole::Member);
    }
}

/// How many groups one user may belong to at once -- created or joined,
/// counted together (2026-09-26 review, L10). Every membership widens the
/// fan-out of `list_shared_trains`/`list_shared_journeys`/shared custom
/// lines for that user, and before this cap a script could create groups
/// without limit. 100 is far above any real social use while still bounding
/// that fan-out. Checked by `routes::groups::create_group` and inside
/// [`consume_invite_link`].
pub const MAX_GROUPS_PER_USER: i64 = 100;

/// How many members one group may have (2026-09-26 review, L10) -- checked
/// inside [`consume_invite_link`], the only path that adds a non-owner
/// member. Same value as [`MAX_GROUPS_PER_USER`]; a group is a circle of
/// people sharing their trains, and each member's shares fan out to every
/// other member, so the cost is quadratic in this number.
pub const MAX_MEMBERS_PER_GROUP: i64 = 100;

/// How many groups `user_id` currently belongs to, in any role.
pub async fn count_memberships_for_user(pool: &PgPool, user_id: &str) -> Result<i64> {
    let count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM group_members WHERE user_id = $1")
        .bind(user_id)
        .fetch_one(pool)
        .await?;
    Ok(count)
}

/// Creates a group with `user_id` as its owner. Refuses with
/// [`crate::data::quota::Exceeded::Groups`] (as the error's source) when
/// they already belong to [`MAX_GROUPS_PER_USER`]: the count runs here,
/// under the user's membership quota lock, so concurrent creates and joins
/// cannot all pass it.
pub async fn create_group(pool: &PgPool, name: &str, user_id: &str) -> Result<String> {
    let id = crate::auth::generate_session_token();
    let mut tx = pool.begin().await?;
    crate::data::quota::lock(&mut tx, crate::data::quota::Kind::GroupMemberships, user_id).await?;
    let memberships: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM group_members WHERE user_id = $1")
            .bind(user_id)
            .fetch_one(&mut *tx)
            .await?;
    if memberships >= MAX_GROUPS_PER_USER {
        return Err(crate::data::quota::Exceeded::Groups.into());
    }
    sqlx::query("INSERT INTO groups (id, name, created_by, created_at) VALUES ($1, $2, $3, NOW())")
        .bind(&id)
        .bind(name)
        .bind(user_id)
        .execute(&mut *tx)
        .await?;
    sqlx::query(
        "INSERT INTO group_members (group_id, user_id, role, joined_at) VALUES ($1, $2, 'owner', NOW())",
    )
    .bind(&id)
    .bind(user_id)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(id)
}

#[derive(Debug, Clone, Serialize, ts_rs::TS)]
#[serde(rename_all = "camelCase")]
pub struct GroupSummary {
    pub id: String,
    pub name: String,
    pub role: GroupRole,
    pub member_count: i64,
}

#[derive(Debug, Clone, sqlx::FromRow)]
struct GroupSummaryRow {
    id: String,
    name: String,
    role: String,
    member_count: i64,
}

pub async fn list_groups_for_user(pool: &PgPool, user_id: &str) -> Result<Vec<GroupSummary>> {
    let rows: Vec<GroupSummaryRow> = sqlx::query_as(
        "SELECT g.id, g.name, gm.role, \
                (SELECT COUNT(*) FROM group_members gm2 WHERE gm2.group_id = g.id) AS member_count \
         FROM groups g \
         JOIN group_members gm ON gm.group_id = g.id \
         WHERE gm.user_id = $1 \
         ORDER BY g.created_at",
    )
    .bind(user_id)
    .fetch_all(pool)
    .await?;

    Ok(rows
        .into_iter()
        .map(|r| GroupSummary {
            id: r.id,
            name: r.name,
            role: GroupRole::from_db(&r.role),
            member_count: r.member_count,
        })
        .collect())
}

/// The calling user's role in a group, or `None` if they aren't a member
/// (including a group that doesn't exist at all) -- every permission
/// check in `crate::routes::groups` funnels through this, mirroring
/// `train_tracking::tracked_train_owner`'s "one lookup, many call sites"
/// shape.
pub async fn get_member_role(
    pool: &PgPool,
    group_id: &str,
    user_id: &str,
) -> Result<Option<GroupRole>> {
    let row: Option<(String,)> =
        sqlx::query_as("SELECT role FROM group_members WHERE group_id = $1 AND user_id = $2")
            .bind(group_id)
            .bind(user_id)
            .fetch_optional(pool)
            .await?;
    Ok(row.map(|(role,)| GroupRole::from_db(&role)))
}

#[derive(Debug, Clone)]
pub struct GroupDetail {
    pub id: String,
    pub name: String,
    pub owner_id: String,
    /// The owner's opaque id (`group_members.public_id`).
    pub owner_member_id: String,
    /// The caller's own opaque id in this group.
    pub member_id: String,
    pub owner_name: Option<String>,
    /// Set only when `owner_name` is `None`; see `GroupMember.display_tag`.
    pub owner_tag: Option<String>,
    pub member_count: i64,
    pub role: GroupRole,
}

#[derive(Debug, Clone, sqlx::FromRow)]
struct GroupDetailRow {
    id: String,
    name: String,
    owner_id: String,
    owner_member_id: String,
    member_id: String,
    owner_name: Option<String>,
    owner_username: Option<String>,
    member_count: i64,
    role: String,
}

/// `None` unless `user_id` is a member of `group_id` -- this app's
/// universal "exists but not yours" 404 convention (never `403` for
/// "doesn't exist or isn't yours" -- see `train_tracking::tracked_train_owner`).
///
/// The inner join below on `role = 'owner'` assumes every group always has
/// exactly one owner row. HAZARD for whoever adds user deletion: the
/// migration's `group_members.user_id ON DELETE CASCADE` removes the
/// owner's own membership row directly if their `users` row is ever
/// deleted, bypassing `remove_member`'s ownership-transfer/group-deletion
/// logic entirely -- this join then finds no owner row and 404s for every
/// remaining member forever (an unreadable-but-not-deleted group). No
/// user-deletion feature exists today, so this is latent, not an active
/// bug; a future one should either run `remove_member`-equivalent logic
/// before deleting the user, or otherwise repair/reassign ownership as
/// part of that deletion.
pub async fn get_group_detail(
    pool: &PgPool,
    group_id: &str,
    user_id: &str,
) -> Result<Option<GroupDetail>> {
    let row: Option<GroupDetailRow> = sqlx::query_as(
        "SELECT g.id, g.name, \
                owner_m.user_id AS owner_id, owner_m.public_id AS owner_member_id, \
                caller.public_id AS member_id, owner_u.name AS owner_name, \
                owner_u.username AS owner_username, \
                (SELECT COUNT(*) FROM group_members gm2 WHERE gm2.group_id = g.id) AS member_count, \
                caller.role AS role \
         FROM groups g \
         JOIN group_members caller ON caller.group_id = g.id AND caller.user_id = $2 \
         JOIN group_members owner_m ON owner_m.group_id = g.id AND owner_m.role = 'owner' \
         JOIN users owner_u ON owner_u.id = owner_m.user_id \
         WHERE g.id = $1",
    )
    .bind(group_id)
    .bind(user_id)
    .fetch_optional(pool)
    .await?;

    Ok(row.map(GroupDetail::from))
}

/// A `From` impl rather than an inline closure in `get_group_detail` for
/// the same reason `GroupMember`/`GroupTrain`/`SharedTrain` have one: the
/// owner's label goes to every member of the group including plain ones,
/// so it gets the identical treatment the other three do, and the only
/// tests that can reach `get_group_detail` itself need a live database
/// (`db_tests`, all `#[ignore]`d).
impl From<GroupDetailRow> for GroupDetail {
    fn from(row: GroupDetailRow) -> Self {
        // Same helper as the member list and shared-train attribution:
        // name-else-username, never an email, a blank is not a label --
        // and the same distinguishing tag when none of that yields one.
        let owner =
            users::MemberDisplay::of(row.owner_name, row.owner_username, &row.id, &row.owner_id);
        GroupDetail {
            id: row.id,
            name: row.name,
            owner_id: row.owner_id,
            owner_member_id: row.owner_member_id,
            member_id: row.member_id,
            owner_name: owner.label,
            owner_tag: owner.tag,
            member_count: row.member_count,
            role: GroupRole::from_db(&row.role),
        }
    }
}

/// SQL predicate: `$user` is an `admin` or the `owner` of group `$group`
/// (`GroupRole::can_manage`). Carried by the mutating statements below so a
/// race or a refactor of the route's own check cannot bypass it.
const MANAGER_OF: &str = "EXISTS (SELECT 1 FROM group_members m \
     WHERE m.group_id = {group} AND m.user_id = {user} AND m.role IN ('owner', 'admin'))";

/// SQL predicate: `$user` is the `owner` of group `$group`
/// (`GroupRole::is_owner`).
const OWNER_OF: &str = "EXISTS (SELECT 1 FROM group_members m \
     WHERE m.group_id = {group} AND m.user_id = {user} AND m.role = 'owner')";

fn predicate(template: &str, group: &str, user: &str) -> String {
    template.replace("{group}", group).replace("{user}", user)
}

/// The caller no longer holds the role the statement needs (their role
/// changed, or they left, after the route's own check). The route maps this
/// to the same `403` its check gives.
#[derive(Debug)]
pub struct NotPermitted;

impl std::fmt::Display for NotPermitted {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("the caller does not hold the required role in this group")
    }
}

impl std::error::Error for NotPermitted {}

/// `false` if no group has that id, or `actor_user_id` is not an `admin` or
/// the `owner` of it (checked in the `UPDATE` itself) -- the route maps this
/// to `404`. The route checks the role first for its `404`/`403` split.
pub async fn rename_group(
    pool: &PgPool,
    group_id: &str,
    actor_user_id: &str,
    new_name: &str,
) -> Result<bool> {
    let result = sqlx::query(&format!(
        "UPDATE groups SET name = $3 WHERE id = $1 AND {}",
        predicate(MANAGER_OF, "$1", "$2")
    ))
    .bind(group_id)
    .bind(actor_user_id)
    .bind(new_name)
    .execute(pool)
    .await?;
    Ok(result.rows_affected() > 0)
}

/// Deletes a group outright. `ON DELETE CASCADE` on `group_members`/
/// `group_trains`/`group_invite_links` (Task 1's migration) means nothing
/// else needs deleting here -- same "the FK graph does the cleanup" shape
/// as `train_tracking::delete_tracked_train`.
///
/// Only the group's `owner` (`actor_user_id`, checked in the same
/// transaction, and again in the `DELETE` itself) may delete it:
/// [`DeleteGroupOutcome::NotFound`] otherwise.
///
/// `expected_member_count` is what the caller was shown (DS-534). When
/// given, the group's current member count (the owner included) is read
/// under the same `groups`-row lock as the delete, and a different number
/// refuses with [`DeleteGroupOutcome::Changed`], writing nothing: someone
/// joined or left after the caller opened the page. A join inserts a
/// `group_members` row, whose foreign key takes a share lock on the group
/// row, so it cannot slip in between the count and the delete. `None`
/// deletes unconditionally.
pub async fn delete_group(
    pool: &PgPool,
    group_id: &str,
    actor_user_id: &str,
    expected_member_count: Option<i64>,
) -> Result<DeleteGroupOutcome> {
    let mut tx = pool.begin().await?;
    let locked: Option<String> =
        sqlx::query_scalar("SELECT id FROM groups WHERE id = $1 FOR UPDATE")
            .bind(group_id)
            .fetch_optional(&mut *tx)
            .await?;
    if locked.is_none() {
        return Ok(DeleteGroupOutcome::NotFound);
    }
    let is_owner: bool = sqlx::query_scalar(&format!("SELECT {}", predicate(OWNER_OF, "$1", "$2")))
        .bind(group_id)
        .bind(actor_user_id)
        .fetch_one(&mut *tx)
        .await?;
    if !is_owner {
        return Ok(DeleteGroupOutcome::NotFound);
    }
    if let Some(expected) = expected_member_count {
        let member_count: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM group_members WHERE group_id = $1")
                .bind(group_id)
                .fetch_one(&mut *tx)
                .await?;
        if member_count != expected {
            return Ok(DeleteGroupOutcome::Changed { member_count });
        }
    }
    let result = sqlx::query(&format!(
        "DELETE FROM groups WHERE id = $1 AND {}",
        predicate(OWNER_OF, "$1", "$2")
    ))
    .bind(group_id)
    .bind(actor_user_id)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(if result.rows_affected() > 0 {
        DeleteGroupOutcome::Deleted
    } else {
        DeleteGroupOutcome::NotFound
    })
}

/// What [`delete_group`] did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DeleteGroupOutcome {
    /// The group was deleted.
    Deleted,
    /// No such group, or the caller is not its owner. Nothing was written.
    NotFound,
    /// The caller said how many members the group had, and it has a
    /// different number now. Nothing was written; `member_count` is the
    /// current count.
    Changed { member_count: i64 },
}

/// Deliberately no `email` field, and the query below deliberately does
/// not select one: nothing about a member list needs an email address, and
/// a column that is never read can never be leaked by a later edit.
#[derive(Debug, Clone, sqlx::FromRow)]
struct GroupMemberRow {
    group_id: String,
    user_id: String,
    public_id: String,
    name: Option<String>,
    username: Option<String>,
    role: String,
    joined_at: DateTime<Utc>,
}

/// Deliberately no `email` field, and `display_name` is deliberately never
/// an email either: `GET /groups/{id}/members` returns this to every
/// current member, and a joined-via-link member has no other relationship
/// with the rest of the group -- shipping their verified email to everyone
/// (as a field of its own, OR quietly as the `displayName` fallback for a
/// member whose `IdP` sent no name) leaks more than the feature needs. The
/// fallback is their `username` instead. `None` means "neither on file",
/// which the frontend renders as its own generic "A member" placeholder.
/// Same rule, same helper (`users::MemberDisplay`), as
/// `GroupTrain.added_by_name` one struct away.
#[derive(Debug, Clone, Serialize, ts_rs::TS)]
#[serde(rename_all = "camelCase")]
pub struct GroupMember {
    /// Deprecated (DS-534 L12): the account id, present ONLY on the
    /// caller's own row and `null` on everybody else's. Use `memberId` and
    /// `isMe`. Removed in a later release.
    pub user_id: Option<String>,
    /// The member's opaque id within this group (`group_members.public_id`):
    /// stable for the membership, different in every group, and not an
    /// account id. The `{member}` of the member routes.
    pub member_id: String,
    /// Whether this is the caller's own membership.
    pub is_me: bool,
    pub display_name: Option<String>,
    /// Set when -- and only when -- `display_name` is `None`: six hex
    /// characters the frontend appends to its own placeholder, so a group
    /// whose `IdP` gives this app no showable name for anybody (Entra ID,
    /// where `preferred_username` is the email-shaped UPN) renders "A
    /// member (#a1b2c3)" per member instead of the same "A member" on
    /// every single row. Derived from this group's id and the member's
    /// account id, so the same person has a different tag in every group,
    /// and never from an email -- see `users::MemberDisplay`.
    pub display_tag: Option<String>,
    pub role: GroupRole,
    pub joined_at: DateTime<Utc>,
}

impl From<GroupMemberRow> for GroupMember {
    fn from(row: GroupMemberRow) -> Self {
        // `users::MemberDisplay`, not a bare `row.name`: a
        // blank-but-present name ("" -- what an IdP with no name on file
        // for the user actually sends) is not a label, and used to render
        // as an empty member row. See that type's own doc comment, and
        // `display_name_collapse_tests` below.
        let display = users::MemberDisplay::of(row.name, row.username, &row.group_id, &row.user_id);
        GroupMember {
            user_id: None,
            member_id: row.public_id,
            is_me: false,
            display_name: display.label,
            display_tag: display.tag,
            role: GroupRole::from_db(&row.role),
            joined_at: row.joined_at,
        }
    }
}

/// Every member of `group_id`, oldest-joined first (so the owner -- always
/// the earliest row, since they're inserted at group-creation time -- sorts
/// to the top). No permission check here: any current member may view the
/// full member list (spec §3) -- the route's own `get_member_role` call
/// gates "is the caller even a member at all."
pub async fn list_members(
    pool: &PgPool,
    group_id: &str,
    viewer_user_id: &str,
) -> Result<Vec<GroupMember>> {
    let rows: Vec<GroupMemberRow> = sqlx::query_as(
        "SELECT gm.group_id, gm.user_id, gm.public_id, u.name, u.username, gm.role, gm.joined_at \
         FROM group_members gm \
         JOIN users u ON u.id = gm.user_id \
         WHERE gm.group_id = $1 \
         ORDER BY gm.joined_at",
    )
    .bind(group_id)
    .fetch_all(pool)
    .await?;
    Ok(rows
        .into_iter()
        .map(|row| {
            let mine = row.user_id == viewer_user_id;
            let mut member = GroupMember::from(row);
            if mine {
                member.user_id = Some(viewer_user_id.to_string());
                member.is_me = true;
            }
            member
        })
        .collect())
}

/// A member named by a members route's `{member}` segment.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedMember {
    pub user_id: String,
    pub member_id: String,
}

/// Resolves a members route's `{member}` segment to a membership of
/// `group_id`: the opaque `memberId` the member list shows (`m_` and 32 hex
/// digits once ds-core's 20261118130000 has run, bare 32 hex digits before
/// it; either form names the member in either state, see
/// `public_id::member_candidates`), or -- for one
/// release, because the pinned frontend still sends it -- the caller's OWN
/// account id (never anyone else's, so a route cannot be used to test
/// whether an account id belongs to a member). `None` when the segment
/// names no membership of the group.
pub async fn resolve_member(
    pool: &PgPool,
    group_id: &str,
    caller_user_id: &str,
    segment: &str,
) -> Result<Option<ResolvedMember>> {
    let row: Option<(String, String)> = sqlx::query_as(
        "SELECT user_id, public_id FROM group_members \
         WHERE group_id = $1 \
           AND (public_id = ANY($2) OR (user_id = $3 AND user_id = $4))",
    )
    .bind(group_id)
    .bind(crate::data::public_id::member_candidates(segment))
    .bind(segment)
    .bind(caller_user_id)
    .fetch_optional(pool)
    .await?;
    Ok(row.map(|(user_id, member_id)| ResolvedMember { user_id, member_id }))
}

/// Promotes a plain `member` to `admin`. A no-op (`false`) if the target
/// isn't currently a plain `member` -- already `admin` or `owner`, or not
/// a member at all -- so this can never accidentally "promote" the owner
/// row itself (its `role` is never `'member'`). Permission checking (only
/// `owner` may promote, per spec §3) is the route's job, repeated in the
/// `UPDATE` (`actor_user_id` must be the group's `owner`) so a race cannot
/// bypass it.
pub async fn promote_to_admin(
    pool: &PgPool,
    group_id: &str,
    actor_user_id: &str,
    target_user_id: &str,
) -> Result<bool> {
    let result = sqlx::query(&format!(
        "UPDATE group_members SET role = 'admin' \
         WHERE group_id = $1 AND user_id = $2 AND role = 'member' AND {}",
        predicate(OWNER_OF, "$1", "$3")
    ))
    .bind(group_id)
    .bind(target_user_id)
    .bind(actor_user_id)
    .execute(pool)
    .await?;
    Ok(result.rows_affected() > 0)
}

/// What [`transfer_ownership`] did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TransferOwnershipOutcome {
    /// The target is now the owner and the previous owner a plain `member`.
    Transferred,
    /// The group is gone, or the actor was not its owner when the group
    /// was locked: a concurrent transfer or leave got there first.
    OwnerChanged,
    /// The target is no longer a member of the group.
    TargetNotMember,
    /// The target is the actor.
    TargetIsActor,
}

/// Hands the group from its owner `actor_user_id` to the member
/// `target_user_id`, in one transaction: the target becomes `owner` and the
/// previous owner stays as a plain `member`. Nothing else moves. Shares
/// (`group_trains`, `group_journeys`, `journey_follows`) are keyed by the
/// member who added them, custom-line grants by the line's owner, and
/// `groups.created_by` and `group_invite_links.created_by` record history
/// only; none of them reads the role, so nothing is rewritten.
///
/// The `groups` row is locked `FOR UPDATE` first, the order and the lock
/// `remove_member` takes, so a concurrent transfer, leave or removal on this
/// group waits and then sees this one's result; the actor and target roles
/// are re-read under that lock. The previous owner is demoted before the
/// target is promoted, so the group never has two owner rows.
pub async fn transfer_ownership(
    pool: &PgPool,
    group_id: &str,
    actor_user_id: &str,
    target_user_id: &str,
) -> Result<TransferOwnershipOutcome> {
    if actor_user_id == target_user_id {
        return Ok(TransferOwnershipOutcome::TargetIsActor);
    }
    let mut tx = pool.begin().await?;
    let group: Option<String> =
        sqlx::query_scalar("SELECT id FROM groups WHERE id = $1 FOR UPDATE")
            .bind(group_id)
            .fetch_optional(&mut *tx)
            .await?;
    if group.is_none() {
        return Ok(TransferOwnershipOutcome::OwnerChanged);
    }
    let actor_role: Option<String> =
        sqlx::query_scalar("SELECT role FROM group_members WHERE group_id = $1 AND user_id = $2")
            .bind(group_id)
            .bind(actor_user_id)
            .fetch_optional(&mut *tx)
            .await?;
    if actor_role.as_deref() != Some("owner") {
        return Ok(TransferOwnershipOutcome::OwnerChanged);
    }
    let target_role: Option<String> =
        sqlx::query_scalar("SELECT role FROM group_members WHERE group_id = $1 AND user_id = $2")
            .bind(group_id)
            .bind(target_user_id)
            .fetch_optional(&mut *tx)
            .await?;
    if target_role.is_none() {
        return Ok(TransferOwnershipOutcome::TargetNotMember);
    }
    sqlx::query("UPDATE group_members SET role = 'member' WHERE group_id = $1 AND user_id = $2")
        .bind(group_id)
        .bind(actor_user_id)
        .execute(&mut *tx)
        .await?;
    sqlx::query("UPDATE group_members SET role = 'owner' WHERE group_id = $1 AND user_id = $2")
        .bind(group_id)
        .bind(target_user_id)
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    Ok(TransferOwnershipOutcome::Transferred)
}

/// Demotes an `admin` back to a plain `member` -- the exact inverse of
/// `promote_to_admin`, and gated the same way (only `owner` may demote;
/// the route's job). A no-op (`false`) if the target isn't currently an
/// `admin` -- already a plain `member`, the `owner`, or not a member at
/// all.
///
/// The `role = 'admin'` predicate is the same structural defense
/// `promote_to_admin`'s `role = 'member'` one is, and it matters more
/// here: the `owner` row's role is never `'admin'`, so this statement can
/// never strip ownership even if a future caller forgets the route's own
/// owner guard. Spec §2.1 makes the creator a PERMANENT owner ("an owner
/// can never be removed or demoted by a co-admin, protecting against
/// being locked out of a group you created"), and this is where that
/// promise is kept at the data layer.
///
/// Like `promote_to_admin`, the `UPDATE` also requires `actor_user_id` to
/// be the group's `owner`.
pub async fn demote_to_member(
    pool: &PgPool,
    group_id: &str,
    actor_user_id: &str,
    target_user_id: &str,
) -> Result<bool> {
    let result = sqlx::query(&format!(
        "UPDATE group_members SET role = 'member' \
         WHERE group_id = $1 AND user_id = $2 AND role = 'admin' AND {}",
        predicate(OWNER_OF, "$1", "$3")
    ))
    .bind(group_id)
    .bind(target_user_id)
    .bind(actor_user_id)
    .execute(pool)
    .await?;
    Ok(result.rows_affected() > 0)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RemoveMemberOutcome {
    /// The target wasn't a member of this group at all -- the route maps
    /// this to `404`.
    NotAMember,
    /// The target was removed. `new_owner` is `Some` exactly when the
    /// removed member was the `owner` and the group still has members left
    /// (§2.1's auto-promotion), `None` otherwise.
    Removed { new_owner: Option<String> },
    /// The target was the `owner` and the only remaining member -- the
    /// whole group was deleted instead of leaving an ownerless, empty
    /// group (§2.1: "An owner attempting to leave a group with no other
    /// members present simply deletes the group instead").
    GroupDeleted,
    /// The target holds the `owner` role and `remover_is_target` was
    /// `false` -- i.e. someone OTHER than the owner tried to remove them.
    /// The route maps this to `403`. See [`remove_member`]'s doc comment
    /// for why this is checked here, inside the locked transaction,
    /// instead of only by the route before calling in (finding #3 of the
    /// 2026-09-25 Low-severity pass).
    OwnerCannotBeRemoved,
    /// The target is the `owner` and the only member, and the caller asked
    /// for the group not to be deleted as a side effect
    /// ([`remove_member_keeping_sole_owner_group`]). Nothing was written; the
    /// route maps this to `409` `owner_must_delete`.
    SoleOwnerMustDelete,
}

/// Removes `target_user_id` from `group_id`, handling every decided edge
/// case from spec §2.1/§2.2 in one transaction:
///
/// 1. Departed-member cleanup: the target's `group_trains` rows
///    (`added_by = target_user_id`) are deleted in the SAME transaction as
///    the membership removal, so a departed member's shared train never
///    lingers attributed to someone no longer in the group.
/// 2. If the target is the `owner` and other members remain, ownership
///    transfers to the longest-standing remaining `admin` (by
///    `joined_at`), or if none exists, the longest-standing remaining
///    `member`.
/// 3. If the target is the `owner` and NO other members remain, the whole
///    group is deleted instead of leaving it ownerless-and-empty.
///
/// Permission checking (self-leave is always allowed; removing someone
/// else requires `admin`/`owner`) is mostly the route's job (Task 7) --
/// this function only encodes what happens to the DATA once a removal is
/// authorized. The one exception is "can never target the `owner`"
/// (`remover_is_target` is `false`): that check is re-validated HERE,
/// inside the same `groups`-row-locked transaction as the removal itself,
/// rather than left solely to a `get_member_role` read the route does
/// beforehand.
///
/// Finding #3 (2026-09-25 Low-severity review, "user" area): the route's
/// old pre-check read the target's role, decided "not the owner, go
/// ahead", and only THEN called this function. Between that read and this
/// function's write, a concurrent call could finish transferring
/// ownership to that very target (the only way ownership changes hands --
/// see this function's own §2.1 handling below -- when the actual owner
/// leaves at the same moment). An admin removing a plain member could
/// therefore land on a request that, by the time it actually executes,
/// removes the group's brand-new owner -- exactly the case §3 ("an admin
/// can never remove the owner") forbids, just with worse timing. Re-reading
/// `target_role` under the `FOR UPDATE` lock this function already takes
/// (finding #3 of the PRIOR review pass, serializing concurrent
/// `remove_member` calls) closes the gap: by the time this check runs, no
/// concurrent `remove_member`/ownership-transfer on this group can still be
/// in flight, so the role read here is authoritative, not stale.
pub async fn remove_member(
    pool: &PgPool,
    group_id: &str,
    target_user_id: &str,
    remover_is_target: bool,
) -> Result<RemoveMemberOutcome> {
    let mut tx = pool.begin().await?;
    let outcome = remove_member_in_tx(&mut tx, group_id, target_user_id, remover_is_target).await?;
    match outcome {
        // Nothing was written on either path; roll back rather than commit
        // an empty transaction, as this function always has.
        RemoveMemberOutcome::NotAMember
        | RemoveMemberOutcome::OwnerCannotBeRemoved
        | RemoveMemberOutcome::SoleOwnerMustDelete => {
            tx.rollback().await?;
        }
        RemoveMemberOutcome::Removed { .. } | RemoveMemberOutcome::GroupDeleted => {
            tx.commit().await?;
        }
    }
    Ok(outcome)
}

/// [`remove_member`] for a member leaving or being removed through the
/// route (DS-534): identical, except that the sole owner leaving is refused
/// ([`RemoveMemberOutcome::SoleOwnerMustDelete`], nothing written) instead
/// of deleting the group. Leaving a group never deletes it silently; the
/// owner deletes it explicitly (`delete_group`). An owner who leaves a group
/// with other members still hands ownership over, as in [`remove_member`].
/// Account deletion keeps the empty-group deletion
/// ([`remove_member_in_tx`]).
pub async fn remove_member_keeping_sole_owner_group(
    pool: &PgPool,
    group_id: &str,
    target_user_id: &str,
    remover_is_target: bool,
) -> Result<RemoveMemberOutcome> {
    let mut tx = pool.begin().await?;
    let outcome = remove_member_inner(
        &mut tx,
        group_id,
        target_user_id,
        remover_is_target,
        SoleOwner::Refuse,
    )
    .await?;
    match outcome {
        RemoveMemberOutcome::NotAMember
        | RemoveMemberOutcome::OwnerCannotBeRemoved
        | RemoveMemberOutcome::SoleOwnerMustDelete => {
            tx.rollback().await?;
        }
        RemoveMemberOutcome::Removed { .. } | RemoveMemberOutcome::GroupDeleted => {
            tx.commit().await?;
        }
    }
    Ok(outcome)
}

/// What [`remove_member_inner`] does when the owner is the only member.
#[derive(Clone, Copy)]
enum SoleOwner {
    /// Delete the group (spec §2.1; account deletion).
    DeleteGroup,
    /// Refuse, writing nothing.
    Refuse,
}

/// [`remove_member`]'s body, run inside a caller-owned transaction and
/// neither committing nor rolling it back. Split out so
/// `data::account::delete_account` can apply the same ownership hand-over
/// (or empty-group deletion) to every group a deleted user belonged to, in
/// the same transaction as the account deletion itself.
pub(crate) async fn remove_member_in_tx(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    group_id: &str,
    target_user_id: &str,
    remover_is_target: bool,
) -> Result<RemoveMemberOutcome> {
    remove_member_inner(
        tx,
        group_id,
        target_user_id,
        remover_is_target,
        SoleOwner::DeleteGroup,
    )
    .await
}

async fn remove_member_inner(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    group_id: &str,
    target_user_id: &str,
    remover_is_target: bool,
    sole_owner: SoleOwner,
) -> Result<RemoveMemberOutcome> {
    // Finding #3 (2026-09-25 review): serializes concurrent `remove_member`
    // calls on the SAME group. Without this, two concurrent departures
    // (e.g. the owner leaving while their would-be successor leaves at the
    // same moment) could interleave: this call's `remaining` count and its
    // successor `SELECT` below could both observe a member row a
    // concurrent call was simultaneously deleting, so the successor
    // `UPDATE` further down would match zero rows while this function
    // still returned `Removed { new_owner: Some(..) }` for an update that
    // never actually happened -- leaving the group with no `owner` row at
    // all (`get_group_detail`'s inner join on `role = 'owner'` then 404s
    // for every remaining member, forever, since nothing else ever
    // repairs it). Taking this lock first forces a second concurrent call
    // on the same group to wait for this transaction to commit (or roll
    // back) before it can even read `group_members`, so it always sees
    // this call's fully-applied result, never a half-applied one. See
    // `remove_member_serializes_concurrent_calls_via_the_groups_row_lock`
    // below for the regression coverage.
    sqlx::query("SELECT id FROM groups WHERE id = $1 FOR UPDATE")
        .bind(group_id)
        .fetch_optional(&mut **tx)
        .await?;

    let target_role: Option<String> =
        sqlx::query_scalar("SELECT role FROM group_members WHERE group_id = $1 AND user_id = $2")
            .bind(group_id)
            .bind(target_user_id)
            .fetch_optional(&mut **tx)
            .await?;
    let Some(target_role) = target_role else {
        return Ok(RemoveMemberOutcome::NotAMember);
    };

    // Finding #3 (2026-09-25 Low-severity review): the authoritative check
    // -- see this function's doc comment -- now that the `FOR UPDATE` lock
    // above guarantees no concurrent `remove_member` on this group is still
    // in flight to race against.
    if target_role == "owner" && !remover_is_target {
        return Ok(RemoveMemberOutcome::OwnerCannotBeRemoved);
    }

    let remaining: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM group_members WHERE group_id = $1 AND user_id != $2",
    )
    .bind(group_id)
    .bind(target_user_id)
    .fetch_one(&mut **tx)
    .await?;

    if target_role == "owner" && remaining == 0 {
        if matches!(sole_owner, SoleOwner::Refuse) {
            return Ok(RemoveMemberOutcome::SoleOwnerMustDelete);
        }
        sqlx::query("DELETE FROM groups WHERE id = $1")
            .bind(group_id)
            .execute(&mut **tx)
            .await?;
        return Ok(RemoveMemberOutcome::GroupDeleted);
    }

    // Departed-member cleanup (§2.2, decided) -- same transaction as the
    // removal below.
    //
    // `custom_line_group_grants` is DELIBERATELY not cleaned up here, a
    // considered divergence from this cleanup rather than an omission --
    // see docs/superpowers/specs/2026-09-12-custom-line-group-sharing-design.md
    // §2.7. The cleanup below exists because a shared train's underlying
    // `train_subscriptions` row is itself private to the departing member
    // and may vanish the moment they untrack it. Neither premise holds for
    // a granted custom line: leaving a group changes nothing about
    // `custom_lines.user_id` (ownership is fixed and has no transfer path
    // at all), and the remaining members' access was granted deliberately
    // by the owner and does not depend on the owner's continued presence.
    // Auto-revoking here would also silently drop the grant on a
    // leave-and-rejoin, with nothing restoring it. The owner keeps three
    // independent ways to revoke at any time: `remove_custom_line_grant`
    // as the granter (which, per that function and its route, works even
    // after they leave), any current `admin`/`owner` removing it, or
    // deleting the line outright (the FK cascades every grant everywhere).
    // `remove_member_does_not_touch_custom_line_group_grants_even_when_the_departing_member_is_the_grantor`
    // pins this.
    // group_journeys follows group_trains's own cleanup precedent, not
    // custom_line_group_grants's persist-after-departure exception -- spec
    // §6: "a journey is an active, live-tracked personal thing, not a
    // static definition."
    sqlx::query("DELETE FROM group_trains WHERE group_id = $1 AND added_by = $2")
        .bind(group_id)
        .bind(target_user_id)
        .execute(&mut **tx)
        .await?;
    sqlx::query("DELETE FROM group_journeys WHERE group_id = $1 AND added_by = $2")
        .bind(group_id)
        .bind(target_user_id)
        .execute(&mut **tx)
        .await?;
    // Their follows of journeys shared into this group (DS-146): a follow
    // lasts only while its share lets them in. Their own journeys' shares
    // just above take everyone else's follows of them by the cascade.
    sqlx::query("DELETE FROM journey_follows WHERE group_id = $1 AND user_id = $2")
        .bind(group_id)
        .bind(target_user_id)
        .execute(&mut **tx)
        .await?;

    // A KICKED member (removed by someone else, not leaving of their own
    // accord) must not be able to walk straight back in (2026-09-26 review,
    // L14). Invite links are group-wide and reusable -- one active link per
    // group, not one per invitee (`rotate_invite_link`) -- so the member
    // being removed has very likely seen the current one, and without this
    // could simply `POST /groups/join/{token}` again until the link expires
    // up to 7 days later. Revoking (not rotating) is deliberate: a rotated
    // replacement's token would only exist in this function's own memory,
    // since tokens are stored hashed and never readable again, so an
    // admin/owner regenerates a fresh link from the group page when they
    // next want to invite someone. A voluntary leave (`remover_is_target`)
    // keeps the link: rejoining a group you left yourself is legitimate.
    if !remover_is_target {
        sqlx::query(
            "UPDATE group_invite_links SET revoked_at = NOW() \
             WHERE group_id = $1 AND revoked_at IS NULL",
        )
        .bind(group_id)
        .execute(&mut **tx)
        .await?;
    }

    sqlx::query("DELETE FROM group_members WHERE group_id = $1 AND user_id = $2")
        .bind(group_id)
        .bind(target_user_id)
        .execute(&mut **tx)
        .await?;

    let mut new_owner = None;
    if target_role == "owner" {
        // Longest-standing remaining admin, or failing that, longest-
        // standing remaining member (§2.1). `(role = 'admin') DESC` sorts
        // every admin ahead of every member; `joined_at ASC` within each
        // group picks the earliest-joined (longest-standing) row.
        // `remaining > 0` (checked above) guarantees this finds a row.
        let successor: Option<(String,)> = sqlx::query_as(
            "SELECT user_id FROM group_members \
             WHERE group_id = $1 \
             ORDER BY (role = 'admin') DESC, joined_at ASC \
             LIMIT 1",
        )
        .bind(group_id)
        .fetch_optional(&mut **tx)
        .await?;
        if let Some((successor_id,)) = successor {
            sqlx::query(
                "UPDATE group_members SET role = 'owner' WHERE group_id = $1 AND user_id = $2",
            )
            .bind(group_id)
            .bind(&successor_id)
            .execute(&mut **tx)
            .await?;
            new_owner = Some(successor_id);
        }
    }

    Ok(RemoveMemberOutcome::Removed { new_owner })
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, ts_rs::TS)]
#[serde(rename_all = "camelCase")]
pub struct InviteLink {
    /// `Some` only when this value came straight from
    /// [`rotate_invite_link`] -- tokens are stored hashed (2026-09-26 review,
    /// L14; `unlisted_links::hash_link_token`, the same SHA-256 scheme
    /// `sessions.id` uses), so [`get_active_invite_link`] can report that a
    /// link is active and when it expires, but can never recover its token.
    pub token: Option<String>,
    pub expires_at: DateTime<Utc>,
}

/// Every link expires 7 days after creation unless rotated (spec §2.3,
/// decided) -- a low-effort mitigation against an old, forgotten, still-
/// valid link being found and reused much later.
const INVITE_LINK_TTL: chrono::Duration = chrono::Duration::days(7);

/// Rotates the group's active invite link: revokes any currently-active
/// link and inserts a fresh one with a new 7-day expiry, in one
/// transaction (spec §2.3: "rotation and 'extend the window' are the same
/// action"). Permission checking (only `admin`/`owner`) is the route's job.
pub async fn rotate_invite_link(
    pool: &PgPool,
    group_id: &str,
    user_id: &str,
) -> Result<InviteLink> {
    let mut tx = pool.begin().await?;
    // `user_id` must still be an `admin` or the `owner`: checked here, in
    // the transaction that writes, not only by the route. `FOR SHARE` keeps
    // the row from changing role until this commits.
    let manager: Option<i32> = sqlx::query_scalar(
        "SELECT 1 FROM group_members \
         WHERE group_id = $1 AND user_id = $2 AND role IN ('owner', 'admin') FOR SHARE",
    )
    .bind(group_id)
    .bind(user_id)
    .fetch_optional(&mut *tx)
    .await?;
    if manager.is_none() {
        tx.rollback().await?;
        return Err(NotPermitted.into());
    }
    sqlx::query(
        "UPDATE group_invite_links SET revoked_at = NOW() \
         WHERE group_id = $1 AND revoked_at IS NULL",
    )
    .bind(group_id)
    .execute(&mut *tx)
    .await?;

    let token = crate::auth::generate_session_token();
    let expires_at = Utc::now() + INVITE_LINK_TTL;
    sqlx::query(
        "INSERT INTO group_invite_links (token_hash, group_id, created_by, created_at, expires_at) \
         VALUES ($1, $2, $3, NOW(), $4)",
    )
    .bind(crate::data::unlisted_links::hash_link_token(&token))
    .bind(group_id)
    .bind(user_id)
    .bind(expires_at)
    .execute(&mut *tx)
    .await?;

    tx.commit().await?;
    Ok(InviteLink {
        token: Some(token),
        expires_at,
    })
}

/// Revokes the group's active invite link with no replacement.
/// Idempotent: `false` if there was nothing active to revoke -- the route
/// still returns `204` either way (revoking an already-revoked/expired
/// link is not an error).
///
/// Only an `admin` or the `owner` (`actor_user_id`, checked in the
/// `UPDATE`) revokes anything.
pub async fn revoke_invite_link(
    pool: &PgPool,
    group_id: &str,
    actor_user_id: &str,
) -> Result<bool> {
    let result = sqlx::query(&format!(
        "UPDATE group_invite_links SET revoked_at = NOW() \
         WHERE group_id = $1 AND revoked_at IS NULL AND {}",
        predicate(MANAGER_OF, "$1", "$2")
    ))
    .bind(group_id)
    .bind(actor_user_id)
    .execute(pool)
    .await?;
    Ok(result.rows_affected() > 0)
}

/// The group's current active invite link, if any -- `None` once revoked
/// or past its `expires_at`. Surfaced on `GET /groups/{id}` for
/// `admin`/`owner` callers only (Task 6) -- there is no dedicated `GET`
/// route for this in the spec's API table (§5 lists only the two mutating
/// invite-link routes), so `GET /groups/{id}`'s own response is extended
/// to carry it; see this plan's self-review note on that extension.
pub async fn get_active_invite_link(pool: &PgPool, group_id: &str) -> Result<Option<InviteLink>> {
    let row: Option<(DateTime<Utc>,)> = sqlx::query_as(
        "SELECT expires_at FROM group_invite_links \
         WHERE group_id = $1 AND revoked_at IS NULL AND expires_at > NOW() \
         ORDER BY created_at DESC LIMIT 1",
    )
    .bind(group_id)
    .fetch_optional(pool)
    .await?;
    Ok(row.map(|(expires_at,)| InviteLink {
        token: None,
        expires_at,
    }))
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, ts_rs::TS)]
#[serde(rename_all = "camelCase")]
pub struct JoinPreview {
    pub group_id: String,
    pub group_name: String,
    pub member_count: i64,
}

/// Resolves a join token to a group preview for the confirm-before-join
/// page (spec §2.3) -- valid iff `revoked_at IS NULL AND expires_at >
/// NOW()`. Never changes membership; see `consume_invite_link` for the
/// actual join. Unauthenticated: the route calling this takes no
/// `AuthenticatedUser` at all, so a not-yet-logged-in visitor can see what
/// they're being asked to join before being sent through login.
pub async fn resolve_invite_link(pool: &PgPool, token: &str) -> Result<Option<JoinPreview>> {
    let row: Option<(String, String, i64)> = sqlx::query_as(
        "SELECT g.id, g.name, (SELECT COUNT(*) FROM group_members gm WHERE gm.group_id = g.id) \
         FROM group_invite_links l \
         JOIN groups g ON g.id = l.group_id \
         WHERE l.token_hash = $1 AND l.revoked_at IS NULL AND l.expires_at > NOW()",
    )
    .bind(crate::data::unlisted_links::hash_link_token(token))
    .fetch_optional(pool)
    .await?;
    Ok(row.map(|(group_id, group_name, member_count)| JoinPreview {
        group_id,
        group_name,
        member_count,
    }))
}

/// What [`consume_invite_link`] did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum JoinOutcome {
    /// Now a member (or already was one -- a re-click is not an error).
    Joined(String),
    /// The token doesn't resolve to a valid, unexpired, unrevoked link --
    /// the route maps this to `404`.
    InvalidLink,
    /// The group already has [`MAX_MEMBERS_PER_GROUP`] members.
    GroupFull,
    /// The caller already belongs to [`MAX_GROUPS_PER_USER`] groups.
    TooManyGroups,
}

/// Consumes a join token: adds the caller to `group_members` as a plain
/// `member` if the token is still valid, or no-ops if they're already a
/// member (e.g. the owner re-clicking their own link, or a double-submit)
/// -- `ON CONFLICT DO NOTHING` on the natural `(group_id, user_id)` PK.
///
/// Refuses (without joining) once the group holds
/// [`MAX_MEMBERS_PER_GROUP`] members or the caller already belongs to
/// [`MAX_GROUPS_PER_USER`] groups -- both checked only for a NEW
/// membership, so an existing member re-clicking always still succeeds.
/// The group's row is locked `FOR UPDATE` (same lock `remove_member`
/// takes) so two concurrent joins can't both pass the member-count check
/// on a group that has room for only one, and the link's validity is
/// re-checked under that lock so a kick that commits while this call waits
/// on it (revoking the link) refuses the join instead of being undone.
pub async fn consume_invite_link(pool: &PgPool, token: &str, user_id: &str) -> Result<JoinOutcome> {
    let mut tx = pool.begin().await?;
    let group_id: Option<String> = sqlx::query_scalar(
        "SELECT group_id FROM group_invite_links \
         WHERE token_hash = $1 AND revoked_at IS NULL AND expires_at > NOW()",
    )
    .bind(crate::data::unlisted_links::hash_link_token(token))
    .fetch_optional(&mut *tx)
    .await?;
    let Some(group_id) = group_id else {
        tx.rollback().await?;
        return Ok(JoinOutcome::InvalidLink);
    };

    // The joiner's membership quota lock first, before the group's row lock
    // (the order `create_group`'s lock and this one keep): two joins of
    // different groups by one user, or a join and a create, cannot both
    // pass the groups-per-user count below.
    crate::data::quota::lock(&mut tx, crate::data::quota::Kind::GroupMemberships, user_id).await?;

    // Lock the group first, THEN re-validate the link under that lock
    // (2026-10-01 review, L14 residual). The lookup above only finds which
    // group the token belongs to; it ran before the lock, so a kick
    // (`remove_member_in_tx`, which takes this same lock, revokes every
    // active link and deletes the member) could commit while this call
    // waits here. Without the re-check below the join would then re-insert
    // the member the kick just removed, through a link the kick revoked.
    // Under READ COMMITTED each statement takes a fresh snapshot, so this
    // re-read, run after the lock is granted, sees whatever the lock holder
    // committed. A group deleted meanwhile (cascading its links) also lands
    // here, as `InvalidLink` rather than an FK error on the insert.
    let locked: Option<String> =
        sqlx::query_scalar("SELECT id FROM groups WHERE id = $1 FOR UPDATE")
            .bind(&group_id)
            .fetch_optional(&mut *tx)
            .await?;
    let still_valid: bool = locked.is_some()
        && sqlx::query_scalar(
            "SELECT EXISTS (SELECT 1 FROM group_invite_links \
             WHERE token_hash = $1 AND group_id = $2 \
               AND revoked_at IS NULL AND expires_at > NOW())",
        )
        .bind(crate::data::unlisted_links::hash_link_token(token))
        .bind(&group_id)
        .fetch_one(&mut *tx)
        .await?;
    if !still_valid {
        tx.rollback().await?;
        return Ok(JoinOutcome::InvalidLink);
    }
    let already_member: bool = sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM group_members WHERE group_id = $1 AND user_id = $2)",
    )
    .bind(&group_id)
    .bind(user_id)
    .fetch_one(&mut *tx)
    .await?;
    if !already_member {
        let members: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM group_members WHERE group_id = $1")
                .bind(&group_id)
                .fetch_one(&mut *tx)
                .await?;
        if members >= MAX_MEMBERS_PER_GROUP {
            tx.rollback().await?;
            return Ok(JoinOutcome::GroupFull);
        }
        let memberships: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM group_members WHERE user_id = $1")
                .bind(user_id)
                .fetch_one(&mut *tx)
                .await?;
        if memberships >= MAX_GROUPS_PER_USER {
            tx.rollback().await?;
            return Ok(JoinOutcome::TooManyGroups);
        }
    }

    sqlx::query(
        "INSERT INTO group_members (group_id, user_id, role, joined_at) \
         VALUES ($1, $2, 'member', NOW()) \
         ON CONFLICT (group_id, user_id) DO NOTHING",
    )
    .bind(&group_id)
    .bind(user_id)
    .execute(&mut *tx)
    .await?;

    tx.commit().await?;
    Ok(JoinOutcome::Joined(group_id))
}

/// Locks `group_id`'s `groups` row `FOR SHARE` and then re-reads the
/// caller's membership, for the share paths ([`add_train_to_group`],
/// [`add_journey_to_group`]). The routes check membership first, but that
/// read runs outside the insert's transaction: a kick or leave
/// ([`remove_member`], which takes the same row `FOR UPDATE` and deletes
/// the departing member's shares) landing between the two would otherwise
/// leave a share attributed to someone no longer in the group, which they
/// could not remove (every group route 404s for a non-member). `FOR SHARE`
/// conflicts with `remove_member`'s `FOR UPDATE`, and the membership read
/// is a separate statement so that, under READ COMMITTED, it takes its
/// snapshot after the lock is granted and sees a removal that committed
/// while this waited. The `groups` row is locked before the train or
/// journey row, the same order `remove_member` takes its locks in.
///
/// Returns `false` if the group is gone or `user_id` is not a member.
async fn lock_group_and_check_member(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    group_id: &str,
    user_id: &str,
) -> Result<bool> {
    let group: Option<String> = sqlx::query_scalar("SELECT id FROM groups WHERE id = $1 FOR SHARE")
        .bind(group_id)
        .fetch_optional(&mut **tx)
        .await?;
    if group.is_none() {
        return Ok(false);
    }
    let member: Option<i32> =
        sqlx::query_scalar("SELECT 1 FROM group_members WHERE group_id = $1 AND user_id = $2")
            .bind(group_id)
            .bind(user_id)
            .fetch_optional(&mut **tx)
            .await?;
    Ok(member.is_some())
}

/// Refuses with [`crate::data::quota::Exceeded::GroupShares`] when
/// `group_id` already has [`crate::data::quota::MAX_SHARES_PER_GROUP`]
/// journeys and trains shared into it, unless `already_shared`: sharing
/// something that is already shared is a no-op and stays one at the cap.
/// Takes the group's share quota lock, held to the end of `tx`, so two
/// requests adding to a group one below the cap cannot both pass. Call
/// after [`lock_group_and_check_member`] (the group row lock comes first),
/// and write the share in the same transaction.
async fn ensure_share_room(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    group_id: &str,
    already_shared: bool,
) -> Result<()> {
    crate::data::quota::lock(tx, crate::data::quota::Kind::GroupShares, group_id).await?;
    if already_shared {
        return Ok(());
    }
    let shares: i64 = sqlx::query_scalar(
        "SELECT (SELECT COUNT(*) FROM group_journeys WHERE group_id = $1) \
              + (SELECT COUNT(*) FROM group_trains WHERE group_id = $1)",
    )
    .bind(group_id)
    .fetch_one(&mut **tx)
    .await?;
    if shares >= crate::data::quota::MAX_SHARES_PER_GROUP {
        return Err(crate::data::quota::Exceeded::GroupShares.into());
    }
    Ok(())
}

/// Adds one of the caller's own tracked trains to a group. Ownership is
/// enforced at the APPLICATION layer, not the DB (spec §2.2) -- the exact
/// `WHERE id = $1 AND user_id = $2` shape `train_tracking.rs` already uses
/// for ticket ownership. Idempotent: re-adding an already-shared train is
/// a silent no-op (`ON CONFLICT DO NOTHING`), matching
/// `insert_custom_line`'s own idempotent-insert precedent.
///
/// Returns `false` if `train_subscription_id` doesn't exist or isn't
/// owned by `user_id`, or if `user_id` is no longer a member of the group
/// ([`lock_group_and_check_member`]) -- the route maps this to `404`,
/// never `403`.
///
/// **The ownership check and the insert now share one transaction (Low
/// finding, 2026-09-25 review) -- this function used to run them as two
/// separate statements, the one pattern [`grant_custom_line`] below
/// deliberately does NOT use and explains why in its own doc comment: a
/// real FK (`group_trains.train_subscription_id REFERENCES
/// train_subscriptions(id)`, see `20260911090000_shared_groups.sql`) sits
/// between the two.** Between this function's own SELECT confirming
/// ownership and its INSERT, a concurrent request untracking that exact
/// train (`train_tracking::delete_tracked_train`, reachable from a second
/// tab/device at any time) could delete the `train_subscriptions` row out
/// from under it -- turning what should be a clean, documented `404` into
/// an FK-violation `500` instead. `FOR KEY SHARE` (not `FOR UPDATE`) is the
/// same minimal lock `grant_custom_line` already uses for the identical
/// shape: it blocks a concurrent DELETE of this row for the rest of this
/// transaction without blocking the owner from renaming/updating it
/// elsewhere, and it's exactly the lock this INSERT's own FK check takes a
/// moment later anyway, so the two are self-compatible.
///
/// **Shares the train's journey (DS-124).** A train tracked on its own is
/// a one-leg journey, and sharing it shares that journey
/// (`group_journeys`, the oldest of the train's own journeys if there are
/// several), so group pages list it with the journeys and members open it
/// at `/journeys/{id}`. Only a train with no journey of its own (one a
/// multi-leg journey uses, or a row an older binary wrote during a
/// rollout) is still shared as a `group_trains` row, which the group
/// pages keep listing until the contract phase.
pub async fn add_train_to_group(
    pool: &PgPool,
    group_id: &str,
    train_subscription_id: i64,
    user_id: &str,
) -> Result<bool> {
    let mut tx = pool.begin().await?;
    if !lock_group_and_check_member(&mut tx, group_id, user_id).await? {
        tx.rollback().await?;
        return Ok(false);
    }
    let owned: Option<(i64,)> = sqlx::query_as(
        "SELECT id FROM train_subscriptions WHERE id = $1 AND user_id = $2 FOR KEY SHARE",
    )
    .bind(train_subscription_id)
    .bind(user_id)
    .fetch_optional(&mut *tx)
    .await?;
    if owned.is_none() {
        tx.rollback().await?;
        return Ok(false);
    }

    let own_journey: Option<i64> = sqlx::query_scalar(concat!(
        "SELECT j.id FROM journeys j \
         JOIN journey_legs jl ON jl.journey_id = j.id \
         WHERE jl.train_subscription_id = $1 AND j.user_id = $2 AND ",
        crate::data::train_tracking::only_leg_of_its_journey_sql!(),
        " ORDER BY j.id LIMIT 1 FOR KEY SHARE OF j"
    ))
    .bind(train_subscription_id)
    .bind(user_id)
    .fetch_optional(&mut *tx)
    .await?;
    if let Some(journey_id) = own_journey {
        let already_shared: bool = sqlx::query_scalar(
            "SELECT EXISTS (SELECT 1 FROM group_journeys WHERE group_id = $1 AND journey_id = $2)",
        )
        .bind(group_id)
        .bind(journey_id)
        .fetch_one(&mut *tx)
        .await?;
        ensure_share_room(&mut tx, group_id, already_shared).await?;
        sqlx::query(
            "INSERT INTO group_journeys (group_id, journey_id, added_by, added_at) \
             VALUES ($1, $2, $3, NOW()) \
             ON CONFLICT (group_id, journey_id) DO NOTHING",
        )
        .bind(group_id)
        .bind(journey_id)
        .bind(user_id)
        .execute(&mut *tx)
        .await?;
    } else {
        let already_shared: bool = sqlx::query_scalar(
            "SELECT EXISTS (SELECT 1 FROM group_trains \
             WHERE group_id = $1 AND train_subscription_id = $2)",
        )
        .bind(group_id)
        .bind(train_subscription_id)
        .fetch_one(&mut *tx)
        .await?;
        ensure_share_room(&mut tx, group_id, already_shared).await?;
        sqlx::query(
            "INSERT INTO group_trains (group_id, train_subscription_id, added_by, added_at) \
             VALUES ($1, $2, $3, NOW()) \
             ON CONFLICT (group_id, train_subscription_id) DO NOTHING",
        )
        .bind(group_id)
        .bind(train_subscription_id)
        .bind(user_id)
        .execute(&mut *tx)
        .await?;
    }
    tx.commit().await?;
    Ok(true)
}

/// Adds one of the caller's own journeys to a group. Ownership is enforced
/// at the APPLICATION layer, not the DB -- the exact `WHERE id = $1 AND
/// user_id = $2` shape [`add_train_to_group`] already uses, now against
/// `journeys` instead of `train_subscriptions` (spec §6: "share requires
/// the caller to own the journey ... same as `add_train_to_group`'s
/// ownership check"). Idempotent: re-adding an already-shared journey is a
/// silent no-op (`ON CONFLICT DO NOTHING`), matching
/// [`add_train_to_group`].
///
/// Returns `false` if `journey_id` doesn't exist or isn't owned by
/// `user_id`, or if `user_id` is no longer a member of the group
/// ([`lock_group_and_check_member`]) -- the route maps this to `404`,
/// never `403`, same as every other ownership check in this file.
///
/// **The ownership check and the insert now share one transaction (Low
/// finding, 2026-09-25 review) -- same fix, same reasoning, as
/// [`add_train_to_group`] just above.** `group_journeys.journey_id`
/// carries a real FK to `journeys(id)` (see
/// `20260922110000_group_journeys.sql`), so the same "ownership confirmed,
/// then the row vanishes before the INSERT" race (here: a concurrent
/// `journeys::delete_journey`) would otherwise surface as an FK-violation
/// `500` instead of the documented `404`. `FOR KEY SHARE` again mirrors
/// `grant_custom_line`'s own minimal lock for the identical shape.
pub async fn add_journey_to_group(
    pool: &PgPool,
    group_id: &str,
    journey_id: i64,
    user_id: &str,
) -> Result<bool> {
    let mut tx = pool.begin().await?;
    if !lock_group_and_check_member(&mut tx, group_id, user_id).await? {
        tx.rollback().await?;
        return Ok(false);
    }
    let owned: Option<(i64,)> =
        sqlx::query_as("SELECT id FROM journeys WHERE id = $1 AND user_id = $2 FOR KEY SHARE")
            .bind(journey_id)
            .bind(user_id)
            .fetch_optional(&mut *tx)
            .await?;
    if owned.is_none() {
        tx.rollback().await?;
        return Ok(false);
    }

    let already_shared: bool = sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM group_journeys WHERE group_id = $1 AND journey_id = $2)",
    )
    .bind(group_id)
    .bind(journey_id)
    .fetch_one(&mut *tx)
    .await?;
    ensure_share_room(&mut tx, group_id, already_shared).await?;
    sqlx::query(
        "INSERT INTO group_journeys (group_id, journey_id, added_by, added_at) \
         VALUES ($1, $2, $3, NOW()) \
         ON CONFLICT (group_id, journey_id) DO NOTHING",
    )
    .bind(group_id)
    .bind(journey_id)
    .bind(user_id)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(true)
}

/// Removes a shared train from a group. `caller_can_manage` should be the
/// route's own already-resolved `GroupRole::can_manage()` for this caller
/// -- an `admin`/`owner` may remove ANY shared train; anyone else may only
/// remove a train THEY added (spec §3: "The member who added it, or any
/// admin/owner"). Returns `false` if no matching row was deleted (unknown
/// id, or a non-manager targeting someone else's shared train) -- the
/// route maps that to `404`.
///
/// Since DS-124 a train is shared through its own journey
/// ([`add_train_to_group`]), so this also removes the group's shares of
/// the train's own journeys (one-leg journeys bound to it), under the same
/// sharer-or-manager rule.
pub async fn remove_train_from_group(
    pool: &PgPool,
    group_id: &str,
    train_subscription_id: i64,
    user_id: &str,
    caller_can_manage: bool,
) -> Result<bool> {
    let mut tx = pool.begin().await?;
    let trains = sqlx::query(
        "DELETE FROM group_trains \
         WHERE group_id = $1 AND train_subscription_id = $2 AND ($4 OR added_by = $3)",
    )
    .bind(group_id)
    .bind(train_subscription_id)
    .bind(user_id)
    .bind(caller_can_manage)
    .execute(&mut *tx)
    .await?;
    let journeys = sqlx::query(concat!(
        "DELETE FROM group_journeys gj \
         WHERE gj.group_id = $1 AND ($4 OR gj.added_by = $3) \
           AND gj.journey_id IN ( \
               SELECT jl.journey_id FROM journey_legs jl \
               JOIN journeys j ON j.id = jl.journey_id \
               JOIN train_subscriptions ts ON ts.id = jl.train_subscription_id \
                    AND ts.user_id = j.user_id \
               WHERE jl.train_subscription_id = $2 AND ",
        crate::data::train_tracking::only_leg_of_its_journey_sql!(),
        ")"
    ))
    .bind(group_id)
    .bind(train_subscription_id)
    .bind(user_id)
    .bind(caller_can_manage)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(trains.rows_affected() + journeys.rows_affected() > 0)
}

/// Removes a shared journey from a group. `caller_can_manage` should be
/// the route's own already-resolved `GroupRole::can_manage()` -- an
/// `admin`/`owner` may remove ANY shared journey; anyone else may only
/// remove one THEY added (spec §6: "unshare is sharer-or-manager", same
/// rule as [`remove_train_from_group`]). Returns `false` if no matching
/// row was deleted -- the route maps that to `404`.
pub async fn remove_journey_from_group(
    pool: &PgPool,
    group_id: &str,
    journey_id: i64,
    user_id: &str,
    caller_can_manage: bool,
) -> Result<bool> {
    let result = if caller_can_manage {
        sqlx::query("DELETE FROM group_journeys WHERE group_id = $1 AND journey_id = $2")
            .bind(group_id)
            .bind(journey_id)
            .execute(pool)
            .await?
    } else {
        sqlx::query(
            "DELETE FROM group_journeys \
             WHERE group_id = $1 AND journey_id = $2 AND added_by = $3",
        )
        .bind(group_id)
        .bind(journey_id)
        .bind(user_id)
        .execute(pool)
        .await?
    };
    Ok(result.rows_affected() > 0)
}

#[derive(Debug, Clone, sqlx::FromRow)]
struct GroupTrainRow {
    group_id: String,
    train_subscription_id: i64,
    train_subscription_public_id: String,
    pin_origin_crs: Option<String>,
    pin_destination_crs: Option<String>,
    pin_origin_name: Option<String>,
    pin_destination_name: Option<String>,
    pin_scheduled_departure: Option<DateTime<Utc>>,
    service_date: chrono::NaiveDate,
    resolution_status: String,
    train_uid: Option<String>,
    status: Option<String>,
    delay_minutes: Option<i32>,
    trains_id: Option<i64>,
    custom_name: Option<String>,
    added_by: String,
    added_by_name: Option<String>,
    added_by_username: Option<String>,
    timetable_on_row: bool,
}

/// A shared train's display shape for `GET /groups/{id}/trains`. Carries
/// exactly the fields `frontend/lib/trackingName.ts`'s
/// `trackedTrainDisplayName` needs to compute the tracker's default name
/// the same way the tracker themselves would see it (spec §4: "never
/// stored, always computed"), plus live status and attribution.
///
/// Deliberately carries NO ticket field, and NO `notificationsEnabled`/
/// exact `trackedAt` field -- spec §4's "Never shown" list. This is a
/// hard constraint: no future edit to this struct or to `list_group_trains`'s
/// query may join `tracked_train_tickets` or select
/// `train_subscriptions.notifications_enabled`/`tracked_at`.
#[derive(Debug, Clone, Serialize, ts_rs::TS)]
#[serde(rename_all = "camelCase")]
pub struct GroupTrain {
    // Deprecated (DS-534): use `train_subscription_public_id`.
    pub train_subscription_id: i64,
    // The tracked train's opaque id (`data::public_id`).
    pub train_subscription_public_id: String,
    pub pin_origin_crs: Option<String>,
    pub pin_destination_crs: Option<String>,
    pub pin_origin_name: Option<String>,
    pub pin_destination_name: Option<String>,
    pub pin_scheduled_departure: Option<DateTime<Utc>>,
    pub service_date: chrono::NaiveDate,
    #[ts(as = "crate::ts_values::ResolutionStatus")]
    pub resolution_status: String,
    pub train_uid: Option<String>,
    #[ts(as = "Option<crate::ts_values::JourneyStatus>")]
    pub status: Option<String>,
    /// The delay at the sharer's own stop (their pin destination), against
    /// the public timetable; see `TrackedTrainState::delay_minutes`.
    pub delay_minutes: Option<i32>,
    /// See `TrackedTrainState::delay_basis`.
    pub delay_basis: Option<crate::data::stop_delay::DelayBasis>,
    /// See `TrackedTrainState::delay_provisional`.
    pub delay_provisional: bool,
    #[serde(skip_serializing)]
    #[ts(skip)]
    pub trains_id: Option<i64>,
    #[serde(skip_serializing)]
    #[ts(skip)]
    pub working_delay_minutes: Option<i32>,
    pub custom_name: Option<String>,
    /// Deprecated (DS-534 L12): the account id of the member who added it, present
    /// ONLY when that member is the caller and `null` for everybody else.
    /// Use `addedByMemberId` and `addedByIsMe`. Removed in a later release.
    pub added_by: Option<String>,
    /// The opaque, per-group id of the member who added it
    /// (`group_members.public_id`); `null` when they have since left.
    pub added_by_member_id: Option<String>,
    /// Whether the member who added it is the caller.
    pub added_by_is_me: bool,
    #[serde(skip_serializing)]
    #[ts(skip)]
    pub added_by_user_id: String,
    pub added_by_name: Option<String>,
    /// Set only when `added_by_name` is `None`, and appended by the
    /// frontend to its "a member" placeholder so two sharers whose `IdP`
    /// gives this app no showable name are still told apart. Same
    /// contract, same derivation, as `GroupMember.display_tag`.
    pub added_by_tag: Option<String>,
    /// `serviceMode`/`liveTracking`, from `schedule_services` (see
    /// `TrackedTrainListItem::service`). A train when unknown. Additive
    /// (2026-10-20).
    #[serde(flatten)]
    pub service: crate::data::schedule_services::ServiceModeFields,
    /// Whether the shared `trains` row carries timetable data, internal:
    /// an input to `tracking_phase`.
    #[serde(skip_serializing)]
    #[ts(skip)]
    pub timetable_on_row: bool,
    /// See `TrackedTrainState::tracking_phase`. Derived from the
    /// subscription's resolution and live status and public timetable data
    /// only, so it widens nothing past the "Never shown" list. Additive
    /// (2026-10-20).
    pub tracking_phase: Option<crate::data::tracking_phase::TrackingPhase>,
    /// See `TrackedTrainState::first_report_expected_at`.
    pub first_report_expected_at: Option<DateTime<Utc>>,
    /// Set for an Iarnród Éireann train (`data::irish_trains`): its code
    /// and service date, for the Irish train page; `null` otherwise.
    /// Additive (2026-11-06).
    pub irish_train: Option<crate::data::irish_trains::IrishTrain>,
}

impl crate::data::stop_delay::PublicDelayFields for GroupTrain {
    fn delay_target(&self) -> Option<crate::data::stop_delay::StopDelayTarget> {
        crate::data::stop_delay::target(
            self.trains_id,
            self.train_uid.as_deref(),
            self.service_date,
            self.pin_destination_crs.as_deref(),
            self.working_delay_minutes,
        )
    }

    fn set_public_delay(&mut self, delay: Option<crate::data::stop_delay::StopDelay>) {
        (self.delay_minutes, self.delay_basis, self.delay_provisional) =
            crate::data::stop_delay::split(delay);
    }
}

impl From<GroupTrainRow> for GroupTrain {
    fn from(row: GroupTrainRow) -> Self {
        let added_by = users::MemberDisplay::of(
            row.added_by_name,
            row.added_by_username,
            &row.group_id,
            &row.added_by,
        );
        GroupTrain {
            train_subscription_id: row.train_subscription_id,
            train_subscription_public_id: row.train_subscription_public_id,
            pin_origin_crs: row.pin_origin_crs,
            pin_destination_crs: row.pin_destination_crs,
            pin_origin_name: row.pin_origin_name,
            pin_destination_name: row.pin_destination_name,
            pin_scheduled_departure: row.pin_scheduled_departure,
            service_date: row.service_date,
            resolution_status: row.resolution_status,
            train_uid: row.train_uid,
            status: row.status,
            delay_minutes: row.delay_minutes,
            delay_basis: None,
            delay_provisional: false,
            trains_id: row.trains_id,
            working_delay_minutes: row.delay_minutes,
            custom_name: row.custom_name,
            added_by: None,
            added_by_member_id: None,
            added_by_is_me: false,
            added_by_user_id: row.added_by,
            // The sharer's `users.name`, else their `users.username` --
            // never the raw internal user_id, and never their email (see
            // `users::MemberDisplay`: attribution shown to a whole group
            // is not the place to reveal one member's email address).
            // Shared with the member list via that same helper so the two
            // can't drift on what counts as a usable name -- a blank one
            // doesn't; see `display_name_collapse_tests` below.
            added_by_name: added_by.label,
            added_by_tag: added_by.tag,
            service: crate::data::schedule_services::ServiceModeFields::default(),
            timetable_on_row: row.timetable_on_row,
            tracking_phase: None,
            first_report_expected_at: None,
            irish_train: None,
        }
    }
}

#[derive(Debug, Clone, sqlx::FromRow)]
struct GroupJourneyRow {
    group_id: String,
    journey_id: i64,
    journey_public_id: String,
    custom_name: Option<String>,
    leg_count: i64,
    // First-leg (lowest surviving `leg_order`, not necessarily `= 1` --
    // see `list_group_journeys`'s own doc comment) identity + live status
    // -- Judgment Call 2: a journey always has at least one leg (Phase 1's
    // migration guarantees this, and `journeys::delete_leg` deletes the
    // whole journey rather than leaving it leg-less), so this join can
    // never come back NULL for a well-formed journey.
    pin_origin_crs: Option<String>,
    pin_destination_crs: Option<String>,
    pin_origin_name: Option<String>,
    pin_destination_name: Option<String>,
    pin_scheduled_departure: Option<DateTime<Utc>>,
    first_origin_crs: Option<String>,
    first_origin_name: Option<String>,
    last_destination_crs: Option<String>,
    last_destination_name: Option<String>,
    service_date: chrono::NaiveDate,
    resolution_status: Option<String>,
    train_uid: Option<String>,
    status: Option<String>,
    delay_minutes: Option<i32>,
    trains_id: Option<i64>,
    added_by: String,
    added_by_name: Option<String>,
    added_by_username: Option<String>,
    timetable_on_row: bool,
    kind: String,
    transit_mode: Option<String>,
    planned_departure: Option<DateTime<Utc>>,
    planned_arrival: Option<DateTime<Utc>>,
    snapshot_kept: bool,
    snapshot_at: Option<DateTime<Utc>>,
    snapshot_delay_minutes: Option<i32>,
    leg_id: i64,
    leg_service_date: chrono::NaiveDate,
    sub_service_date: Option<chrono::NaiveDate>,
    leg_origin_crs: Option<String>,
    leg_destination_crs: Option<String>,
    train_completed: bool,
}

/// A shared journey's display shape for `GET /groups/{id}/journeys` --
/// `GroupTrain`'s direct analogue, one level up. Carries the FIRST leg's
/// identity/live-status fields (Judgment Call 2 in this feature's plan) so
/// the group page can render something useful without duplicating a
/// worst-status-across-legs rollup that belongs to the journey's own
/// detail page instead. `legCount` lets the row at least signal "there's
/// more" for a multi-leg journey once Phase 2 ships.
///
/// Same hard privacy constraint `GroupTrain` documents: no ticket field,
/// no `notificationsEnabled`/exact `addedAt` -- a shared journey's group
/// row must never widen past what `group_trains` already decided was safe
/// to show a fellow member for the underlying tracked-train resource.
#[expect(
    clippy::struct_excessive_bools,
    reason = "a wire response: each flag is an independent fact for the client"
)]
#[derive(Debug, Clone, Serialize, ts_rs::TS)]
#[serde(rename_all = "camelCase")]
pub struct GroupJourney {
    // Deprecated (DS-534): use `journey_public_id`.
    pub journey_id: i64,
    // The journey's opaque id.
    pub journey_public_id: String,
    pub custom_name: Option<String>,
    pub leg_count: i64,
    pub pin_origin_crs: Option<String>,
    pub pin_destination_crs: Option<String>,
    pub pin_origin_name: Option<String>,
    pub pin_destination_name: Option<String>,
    pub pin_scheduled_departure: Option<DateTime<Utc>>,
    /// The journey's own ends, for naming it: the first leg's planned
    /// origin and the LAST leg's planned destination (`journey_legs`, not
    /// the first leg's train pin above, which is empty until that leg is
    /// matched and names only that leg). Names via `stations`, `None` when
    /// unresolved. Additive (2026-10-20).
    pub first_origin_crs: Option<String>,
    pub first_origin_name: Option<String>,
    pub last_destination_crs: Option<String>,
    pub last_destination_name: Option<String>,
    pub service_date: chrono::NaiveDate,
    #[ts(as = "Option<crate::ts_values::ResolutionStatus>")]
    pub resolution_status: Option<String>,
    pub train_uid: Option<String>,
    #[ts(as = "Option<crate::ts_values::JourneyStatus>")]
    pub status: Option<String>,
    /// The delay at the sharer's own stop (their pin destination), against
    /// the public timetable; see `TrackedTrainState::delay_minutes`.
    pub delay_minutes: Option<i32>,
    /// See `TrackedTrainState::delay_basis`.
    pub delay_basis: Option<crate::data::stop_delay::DelayBasis>,
    /// See `TrackedTrainState::delay_provisional`.
    pub delay_provisional: bool,
    #[serde(skip_serializing)]
    #[ts(skip)]
    pub trains_id: Option<i64>,
    #[serde(skip_serializing)]
    #[ts(skip)]
    pub working_delay_minutes: Option<i32>,
    /// Deprecated (DS-534 L12): the account id of the member who added it, present
    /// ONLY when that member is the caller and `null` for everybody else.
    /// Use `addedByMemberId` and `addedByIsMe`. Removed in a later release.
    pub added_by: Option<String>,
    /// The opaque, per-group id of the member who added it
    /// (`group_members.public_id`); `null` when they have since left.
    pub added_by_member_id: Option<String>,
    /// Whether the member who added it is the caller.
    pub added_by_is_me: bool,
    #[serde(skip_serializing)]
    #[ts(skip)]
    pub added_by_user_id: String,
    pub added_by_name: Option<String>,
    /// Same contract as `GroupTrain.added_by_tag`.
    pub added_by_tag: Option<String>,
    /// `serviceMode`/`liveTracking` of the summarised leg's train, from
    /// `schedule_services`; absent (not `train`) when that leg has no
    /// matched train. Additive (2026-10-20).
    #[serde(flatten)]
    pub service: crate::data::schedule_services::OptionalServiceModeFields,
    /// Whether the leg's `trains` row carries timetable data, internal: an
    /// input to `tracking_phase`.
    #[serde(skip_serializing)]
    #[ts(skip)]
    pub timetable_on_row: bool,
    /// The summarised leg's `trackingPhase` (see
    /// `TrackedTrainState::tracking_phase`); `None` for an open or
    /// untracked leg. Additive (2026-10-20).
    pub tracking_phase: Option<crate::data::tracking_phase::TrackingPhase>,
    /// See `TrackedTrainState::first_report_expected_at`.
    pub first_report_expected_at: Option<DateTime<Utc>>,
    /// The summarised leg's kind: `train` or `untracked`. The row
    /// summarises the journey's first train leg, else its first leg, so
    /// `untracked` means the journey has no train legs. Additive
    /// (2026-10-20).
    #[ts(as = "crate::ts_values::JourneyLegKind")]
    pub kind: String,
    /// The untracked leg's mode (`tube`, `walk`, ...); `None` on a train
    /// leg.
    #[ts(as = "Option<crate::ts_values::TransitMode>")]
    pub transit_mode: Option<String>,
    /// The untracked leg's planned times; `None` on a train leg.
    pub planned_departure: Option<DateTime<Utc>>,
    pub planned_arrival: Option<DateTime<Utc>>,
    /// The untracked leg's clock-only state; `None` on a train leg.
    pub untracked_status: Option<crate::data::journeys::UntrackedStatus>,
    /// Whether the CALLER follows this journey (DS-146,
    /// `journey_follows`); set by the route, `false` here.
    pub following: bool,
    /// Set for an Iarnród Éireann train (`data::irish_trains`): its code
    /// and service date, for the Irish train page; `null` otherwise.
    /// Additive (2026-11-06).
    pub irish_train: Option<crate::data::irish_trains::IrishTrain>,
    /// Where the summarised train leg's detail comes from (additive,
    /// 2026-11-24), as on `GET /Journeys/mine`: `live` while the train's
    /// data is held; `snapshot` once it is pruned but the leg kept its own
    /// copy; `unavailable` when pruned and no copy was kept. `null` for an
    /// open or untracked leg. For `snapshot` and `unavailable` the leg's
    /// recorded outcome, when there is one, fills `status` (`completed` or
    /// `cancelled`) and `delayMinutes`. Only the outcome is read: never the
    /// copy's document.
    pub train_detail: Option<crate::data::leg_snapshot::TrainDetail>,
    /// When the leg's copy was last written; set only with `snapshot`.
    pub snapshot_at: Option<DateTime<Utc>>,
    /// Whether the leg holds a copy, internal: with a missing `trains` row
    /// it makes `train_detail` `snapshot`.
    #[serde(skip_serializing)]
    #[ts(skip)]
    pub snapshot_kept: bool,
    /// The leg's recorded arrival delay when its train was pruned,
    /// internal.
    #[serde(skip_serializing)]
    #[ts(skip)]
    pub snapshot_delay_minutes: Option<i32>,
    /// Whether the passenger has got to the summarised train leg's own
    /// destination (additive, 2026-12-18), judged as on `GET
    /// /Journeys/{id}` (`legs[].arrivedAtDestination`,
    /// `data::leg_arrival`). `delayMinutes` is the delay at that
    /// destination, not at the subscription's pin. `false` for an
    /// untracked leg and one with no matched train or no trusted outcome.
    pub arrived_at_destination: bool,
    /// When the train reported its arrival at the leg's destination, when
    /// known; `null` before it, and for a leg recorded without one.
    pub arrived_at: Option<DateTime<Utc>>,
    /// The service date of the leg the row summarises (additive,
    /// 2026-12-24): the journey's first train leg, else its first leg. For
    /// a leg with a train it is the date that train runs under, which for
    /// one running past midnight is the day it started. `serviceDate` is
    /// the journey's first leg's date, which can be earlier. An earlier
    /// `legServiceDate` alone does not mean the train has finished: check
    /// `status` too. Never `null`, as a journey always has a leg.
    pub leg_service_date: chrono::NaiveDate,
    /// The summarised leg's own ends and ids, internal: what
    /// `data::leg_arrival` judges the leg on.
    #[serde(skip_serializing)]
    #[ts(skip)]
    pub leg: SummarisedLeg,
}

impl crate::data::stop_delay::PublicDelayFields for GroupJourney {
    fn delay_target(&self) -> Option<crate::data::stop_delay::StopDelayTarget> {
        crate::data::stop_delay::target(
            self.trains_id,
            self.train_uid.as_deref(),
            self.leg.lookup_date(),
            self.pin_destination_crs.as_deref(),
            self.working_delay_minutes,
        )
    }

    fn set_public_delay(&mut self, delay: Option<crate::data::stop_delay::StopDelay>) {
        (self.delay_minutes, self.delay_basis, self.delay_provisional) =
            crate::data::stop_delay::split(delay);
    }
}

impl From<GroupJourneyRow> for GroupJourney {
    fn from(row: GroupJourneyRow) -> Self {
        let added_by = users::MemberDisplay::of(
            row.added_by_name,
            row.added_by_username,
            &row.group_id,
            &row.added_by,
        );
        let leg = SummarisedLeg {
            id: row.leg_id,
            service_date: row.leg_service_date,
            subscription_service_date: row.sub_service_date,
            origin_crs: row.leg_origin_crs,
            destination_crs: row.leg_destination_crs,
            train_completed: row.train_completed,
        };
        GroupJourney {
            journey_id: row.journey_id,
            journey_public_id: row.journey_public_id,
            custom_name: row.custom_name,
            leg_count: row.leg_count,
            pin_origin_crs: row.pin_origin_crs,
            pin_destination_crs: row.pin_destination_crs,
            pin_origin_name: row.pin_origin_name,
            pin_destination_name: row.pin_destination_name,
            pin_scheduled_departure: row.pin_scheduled_departure,
            first_origin_crs: row.first_origin_crs,
            first_origin_name: row.first_origin_name,
            last_destination_crs: row.last_destination_crs,
            last_destination_name: row.last_destination_name,
            service_date: row.service_date,
            resolution_status: row.resolution_status,
            train_uid: row.train_uid,
            status: row.status,
            delay_minutes: row.delay_minutes,
            delay_basis: None,
            delay_provisional: false,
            trains_id: row.trains_id,
            working_delay_minutes: row.delay_minutes,
            added_by: None,
            added_by_member_id: None,
            added_by_is_me: false,
            added_by_user_id: row.added_by,
            added_by_name: added_by.label,
            added_by_tag: added_by.tag,
            service: crate::data::schedule_services::OptionalServiceModeFields(None),
            timetable_on_row: row.timetable_on_row,
            tracking_phase: None,
            first_report_expected_at: None,
            irish_train: None,
            kind: row.kind,
            transit_mode: row.transit_mode,
            planned_departure: row.planned_departure,
            planned_arrival: row.planned_arrival,
            untracked_status: None,
            following: false,
            train_detail: None,
            snapshot_at: row.snapshot_at,
            snapshot_kept: row.snapshot_kept,
            snapshot_delay_minutes: row.snapshot_delay_minutes,
            arrived_at_destination: false,
            arrived_at: None,
            leg_service_date: leg.lookup_date(),
            leg,
        }
    }
}

/// Row cap on each group content list (DB2-19): a group's trains,
/// journeys and custom lines, and the caller's shared custom lines. Members
/// are capped at 100, but what each member can share was not, so these
/// lists were unbounded. Each list keeps its newest rows past the cap; the
/// per-group lists still return them oldest-first. Far above real use.
pub const MAX_GROUP_LIST_ITEMS: i64 = 500;

// `trackingPhase` and `serviceMode`/`liveTracking` on the group and shared
// rows (2026-10-20), the same derivation the owner's own lists use
// (`TrackedTrainListItem`, `journeys::JourneyListItem`), so a train reads
// the same on every page. The inputs are the subscription's resolution and
// live status, its train UID and date, and public timetable data: nothing
// the rows did not already show.

/// The phase and mode impls for a shared train row: always about a train.
macro_rules! impl_train_states {
    ($row:ty) => {
        impl crate::data::tracking_phase::PhaseRow for $row {
            fn phase_key(&self) -> Option<(&str, chrono::NaiveDate)> {
                self.train_uid
                    .as_deref()
                    .map(|uid| (uid, self.service_date))
            }

            fn phase_signals(&self) -> crate::data::tracking_phase::PhaseSignals<'_> {
                crate::data::tracking_phase::PhaseSignals {
                    applies: self.irish_train.is_none(),
                    activated: self.resolution_status == "resolved",
                    status: self.status.as_deref(),
                    timetable_on_row: self.timetable_on_row,
                }
            }

            fn set_phase(
                &mut self,
                phase: crate::data::tracking_phase::TrackingPhase,
                expected: Option<DateTime<Utc>>,
            ) {
                self.tracking_phase = Some(phase);
                self.first_report_expected_at = expected;
            }
        }

        impl crate::data::irish_trains::IrishTrainRow for $row {
            fn train_key(&self) -> Option<(&str, chrono::NaiveDate)> {
                self.train_uid
                    .as_deref()
                    .map(|uid| (uid, self.service_date))
            }

            fn set_irish_train(&mut self, train: crate::data::irish_trains::IrishTrain) {
                self.irish_train = Some(train);
            }

            fn lacks_state(&self) -> bool {
                self.status.is_none()
            }

            fn set_board_state(
                &mut self,
                state: common::island_of_ireland::train_state::CurrentState,
            ) {
                self.status = Some(state.status.to_owned());
                self.working_delay_minutes = state.delay_minutes;
                self.delay_minutes = state.delay_minutes;
                self.delay_basis = state
                    .delay_minutes
                    .map(|_| crate::data::stop_delay::DelayBasis::Working);
                self.delay_provisional = false;
            }
        }

        impl crate::data::schedule_services::HasServiceMode for $row {
            fn schedule_key(&self) -> Option<(&str, chrono::NaiveDate)> {
                self.train_uid
                    .as_deref()
                    .map(|uid| (uid, self.service_date))
            }

            fn set_service_mode(&mut self, mode: crate::data::schedule_services::ServiceMode) {
                self.service = crate::data::schedule_services::ServiceModeFields(mode);
            }
        }
    };
}

/// The same for a shared journey row, whose summarised leg may be an open
/// train leg (no subscription) or an untracked one: neither has a phase or
/// a service mode, and the untracked one gets its clock-only status.
macro_rules! impl_journey_states {
    ($row:ty) => {
        impl $row {
            /// The summarised leg is a train leg with a train picked.
            fn has_train(&self) -> bool {
                self.kind == crate::data::journeys::LEG_KIND_TRAIN
                    && self.resolution_status.is_some()
            }

            /// The untracked leg's status at `now`, by the same rule as
            /// `GET /Journeys/mine`.
            fn set_untracked_status_at(&mut self, now: DateTime<Utc>) {
                if let (Some(departure), Some(arrival)) =
                    (self.planned_departure, self.planned_arrival)
                {
                    self.untracked_status = Some(crate::data::journeys::untracked_status(
                        departure, arrival, now,
                    ));
                }
            }
        }

        impl crate::data::tracking_phase::PhaseRow for $row {
            fn phase_key(&self) -> Option<(&str, chrono::NaiveDate)> {
                self.train_uid
                    .as_deref()
                    .map(|uid| (uid, self.leg.lookup_date()))
            }

            fn phase_signals(&self) -> crate::data::tracking_phase::PhaseSignals<'_> {
                crate::data::tracking_phase::PhaseSignals {
                    applies: self.has_train() && self.irish_train.is_none(),
                    activated: self.resolution_status.as_deref() == Some("resolved"),
                    status: self.status.as_deref(),
                    timetable_on_row: self.timetable_on_row,
                }
            }

            fn set_phase(
                &mut self,
                phase: crate::data::tracking_phase::TrackingPhase,
                expected: Option<DateTime<Utc>>,
            ) {
                self.tracking_phase = Some(phase);
                self.first_report_expected_at = expected;
            }
        }

        impl crate::data::irish_trains::IrishTrainRow for $row {
            fn train_key(&self) -> Option<(&str, chrono::NaiveDate)> {
                self.train_uid
                    .as_deref()
                    .map(|uid| (uid, self.leg.lookup_date()))
            }

            fn set_irish_train(&mut self, train: crate::data::irish_trains::IrishTrain) {
                self.irish_train = Some(train);
            }

            fn lacks_state(&self) -> bool {
                self.status.is_none()
            }

            fn set_board_state(
                &mut self,
                state: common::island_of_ireland::train_state::CurrentState,
            ) {
                self.status = Some(state.status.to_owned());
                self.working_delay_minutes = state.delay_minutes;
                self.delay_minutes = state.delay_minutes;
                self.delay_basis = state
                    .delay_minutes
                    .map(|_| crate::data::stop_delay::DelayBasis::Working);
                self.delay_provisional = false;
            }
        }

        impl crate::data::schedule_services::HasServiceMode for $row {
            fn schedule_key(&self) -> Option<(&str, chrono::NaiveDate)> {
                if !self.has_train() {
                    return None;
                }
                self.train_uid
                    .as_deref()
                    .map(|uid| (uid, self.leg.lookup_date()))
            }

            fn set_service_mode(&mut self, mode: crate::data::schedule_services::ServiceMode) {
                // `attach` sets a train on every row it has no key for; an
                // open or untracked leg has no train to describe.
                self.service = crate::data::schedule_services::OptionalServiceModeFields(
                    self.has_train()
                        .then_some(crate::data::schedule_services::ServiceModeFields(mode)),
                );
            }
        }
    };
}

impl_train_states!(GroupTrain);
impl_train_states!(SharedTrain);
impl_journey_states!(GroupJourney);
impl_journey_states!(SharedJourney);

/// The journey row's summarised leg, as `data::leg_arrival` judges it:
/// the leg's own ends (`leg_crs_sql`: its own code, else the pin's, else
/// the train's), not the subscription's pin.
#[derive(Debug, Clone, Default)]
pub struct SummarisedLeg {
    pub id: i64,
    pub service_date: chrono::NaiveDate,
    pub subscription_service_date: Option<chrono::NaiveDate>,
    pub origin_crs: Option<String>,
    pub destination_crs: Option<String>,
    /// The train's current status is `completed` (not the leg's recorded
    /// outcome).
    pub train_completed: bool,
}

impl SummarisedLeg {
    /// The date the leg's train is looked up on: the subscription's, as the
    /// journey page's tracked state has it, else the leg's own.
    fn lookup_date(&self) -> chrono::NaiveDate {
        self.subscription_service_date.unwrap_or(self.service_date)
    }
}

/// The columns [`SummarisedLeg`] is read from, for the query's `jl` leg
/// (and its `ts` subscription, `tr` train and `cs` state).
fn summarised_leg_sql() -> String {
    use crate::data::journeys::{LegEnd, leg_crs_sql};
    let origin = leg_crs_sql(LegEnd::Origin, "jl", "ts", "tr");
    let destination = leg_crs_sql(LegEnd::Destination, "jl", "ts", "tr");
    format!(
        "jl.id AS leg_id, jl.service_date AS leg_service_date, \
         ts.service_date AS sub_service_date, {origin} AS leg_origin_crs, \
         {destination} AS leg_destination_crs, \
         COALESCE(cs.status = 'completed', FALSE) AS train_completed"
    )
}

/// A journey row whose delay is judged at its summarised leg's own
/// destination (`data::leg_arrival`), as the journey page judges each leg.
trait HasLegArrival: crate::data::stop_delay::PublicDelayFields {
    /// The leg's judging input; `None` for an untracked or open leg.
    fn leg_input(&self) -> Option<crate::data::leg_arrival::LegInput>;
    fn set_arrival(&mut self, arrived: bool, at: Option<DateTime<Utc>>);
}

macro_rules! impl_leg_arrival {
    ($row:ty) => {
        impl HasLegArrival for $row {
            fn leg_input(&self) -> Option<crate::data::leg_arrival::LegInput> {
                if !self.has_train() {
                    return None;
                }
                Some(crate::data::leg_arrival::LegInput {
                    leg_id: self.leg.id,
                    leg_service_date: self.leg.service_date,
                    trains_id: self.trains_id,
                    train_uid: self.train_uid.clone(),
                    service_date: self.leg.lookup_date(),
                    destination: self.leg.destination_crs.clone()?,
                    origin: self.leg.origin_crs.clone(),
                    working_delay_minutes: self.working_delay_minutes,
                    pin_origin_crs: self.pin_origin_crs.clone(),
                    pin_scheduled_departure: self.pin_scheduled_departure,
                    train_completed: self.leg.train_completed,
                })
            }

            fn set_arrival(&mut self, arrived: bool, at: Option<DateTime<Utc>>) {
                self.arrived_at_destination = arrived;
                self.arrived_at = at;
            }
        }
    };
}

impl_leg_arrival!(GroupJourney);
impl_leg_arrival!(SharedJourney);

/// Replaces each journey row's delay with the one at its summarised leg's
/// own destination, and fills `arrivedAtDestination`/`arrivedAt`, by the
/// rule the journey page serves (`leg_arrival::judge_legs`, the same code):
/// the evidence of arrival, a trusted recorded outcome, else the forecast.
/// Batched for the whole list (three reads, one row per distinct leg
/// however many groups share it). A row the judgement does not cover (no
/// destination, or a pruned train with nothing recorded) keeps the delay at
/// the subscription's pin, as before.
async fn apply_leg_arrivals<T: HasLegArrival>(pool: &PgPool, items: &mut [T]) -> Result<()> {
    use std::collections::HashMap;
    let mut slot_of_leg: HashMap<i64, usize> = HashMap::new();
    let mut inputs: Vec<Option<crate::data::leg_arrival::LegInput>> = Vec::new();
    let slots: Vec<Option<usize>> = items
        .iter()
        .map(|item| {
            let input = item.leg_input()?;
            Some(*slot_of_leg.entry(input.leg_id).or_insert_with(|| {
                inputs.push(Some(input));
                inputs.len() - 1
            }))
        })
        .collect();
    let arrivals = match crate::data::leg_arrival::judge_legs(pool, &inputs).await {
        Ok(arrivals) => arrivals,
        Err(err) => {
            tracing::warn!(error = ?err, "could not read leg arrivals; serving the pin-based delay");
            vec![crate::data::leg_arrival::LegArrival::default(); inputs.len()]
        }
    };
    let mut fallback = Vec::new();
    let mut targets = Vec::new();
    for (index, (item, slot)) in items.iter_mut().zip(slots).enumerate() {
        match slot.map(|slot| arrivals[slot]) {
            Some(arrival) if arrival.retargeted => {
                item.set_public_delay(arrival.delay);
                item.set_arrival(arrival.arrived, arrival.arrived_at);
            }
            _ => {
                if let Some(target) = item.delay_target() {
                    fallback.push(index);
                    targets.push(target);
                }
            }
        }
    }
    if !targets.is_empty() {
        let delays = crate::data::stop_delay::stop_delays(pool, &targets).await?;
        for (index, delay) in fallback.into_iter().zip(delays) {
            items[index].set_public_delay(delay);
        }
    }
    Ok(())
}

/// `serviceMode` and `trackingPhase` for group and shared rows. Both
/// lookups are best effort: a failure leaves the defaults (a train, or no
/// mode on a journey row; no phase).
async fn attach_train_states<T>(pool: &PgPool, items: &mut [T], now: DateTime<Utc>)
where
    T: crate::data::tracking_phase::PhaseRow
        + crate::data::schedule_services::HasServiceMode
        + crate::data::irish_trains::IrishTrainRow,
{
    // First: an Irish row has no phase, and takes its state from the
    // boards until the writer has written one.
    crate::data::irish_trains::attach(pool, items, now).await;
    attach_mode_and_phase(pool, items, now).await;
}

/// [`attach_train_states`] without the Irish board state, which a journey
/// row takes first (before its leg is judged, as the journey page's tracked
/// state has it before `leg_arrival`).
async fn attach_mode_and_phase<T>(pool: &PgPool, items: &mut [T], now: DateTime<Utc>)
where
    T: crate::data::tracking_phase::PhaseRow + crate::data::schedule_services::HasServiceMode,
{
    crate::data::schedule_services::attach(pool, items).await;
    crate::data::tracking_phase::attach(pool, items, now).await;
}

/// Every train shared into `group_id`, oldest-shared first. No permission
/// check here -- the route's own `get_member_role` call gates "is the
/// caller even a member." See `GroupTrain`'s own doc comment for the
/// hard ticket/notification-privacy constraint this query must never
/// violate.
pub async fn list_group_trains(pool: &PgPool, group_id: &str) -> Result<Vec<GroupTrain>> {
    let rows: Vec<GroupTrainRow> = sqlx::query_as(
        "SELECT gt.group_id, gt.train_subscription_id, \
                ts.public_id AS train_subscription_public_id, \
                COALESCE(ts.pin_origin_crs, tr.origin_crs) AS pin_origin_crs, \
                COALESCE(ts.pin_destination_crs, tr.destination_crs) AS pin_destination_crs, \
                COALESCE(so.name, tr.origin_name) AS pin_origin_name, \
                COALESCE(sd.name, tr.destination_name) AS pin_destination_name, \
                COALESCE(ts.pin_scheduled_departure, tr.scheduled_departure) \
                    AS pin_scheduled_departure, \
                ts.service_date, ts.resolution_status, \
                tr.train_uid, cs.status, cs.delay_minutes, ts.trains_id, ts.custom_name, \
                gt.added_by, u.name AS added_by_name, u.username AS added_by_username, \
                (tr.calling_points IS NOT NULL OR tr.origin_crs IS NOT NULL) AS timetable_on_row \
         FROM group_trains gt \
         JOIN train_subscriptions ts ON ts.id = gt.train_subscription_id \
         JOIN users u ON u.id = gt.added_by \
         LEFT JOIN trains tr ON tr.id = ts.trains_id \
         LEFT JOIN train_current_state cs ON cs.trains_id = ts.trains_id \
         LEFT JOIN stations so ON so.crs = UPPER(COALESCE(ts.pin_origin_crs, tr.origin_crs))::bpchar \
         LEFT JOIN stations sd ON sd.crs = UPPER(COALESCE(ts.pin_destination_crs, tr.destination_crs))::bpchar \
         WHERE gt.group_id = $1 \
         ORDER BY gt.added_at DESC, gt.train_subscription_id DESC \
         LIMIT $2",
    )
    .bind(group_id)
    .bind(MAX_GROUP_LIST_ITEMS)
    .fetch_all(pool)
    .await?;
    // Newest `MAX_GROUP_LIST_ITEMS` fetched, returned oldest-first as before.
    let mut items: Vec<GroupTrain> = rows.into_iter().rev().map(GroupTrain::from).collect();
    crate::data::stop_delay::apply_public_delays(pool, &mut items).await?;
    attach_train_states(pool, &mut items, Utc::now()).await;
    Ok(items)
}

/// A matched train leg whose `trains` row was pruned (`leg_snapshot`) shows
/// its recorded outcome, from the leg's own `final_*` columns (the sweep and
/// a restore both write them; the snapshot document is never read, so no
/// row detoasts it, and the query gains no join). Returns the status
/// expression for `status` (the live one, else the recorded outcome) and
/// the select-list columns `snapshot_kept`, `snapshot_at` and
/// `snapshot_delay_minutes`, for the row's leg `jl` and subscription `ts`.
/// Only status, delay and whether a copy exists reach a member: the same
/// level of detail a live train gives them.
fn pruned_leg_sql() -> (String, String) {
    let pruned = "(jl.kind = 'train' AND ts.id IS NOT NULL AND ts.trains_id IS NULL \
                   AND ts.resolution_status IN ('resolved', 'schedule_matched'))";
    let status = format!(
        "COALESCE(cs.status, (CASE WHEN {pruned} AND jl.final_recorded_at IS NOT NULL \
              THEN CASE jl.final_train_cancelled WHEN TRUE THEN 'cancelled' \
                                                 WHEN FALSE THEN 'completed' END END))"
    );
    let cols = format!(
        "(jl.final_snapshot IS NOT NULL) AS snapshot_kept, \
                (CASE WHEN jl.final_snapshot IS NOT NULL THEN jl.final_snapshot_at END) \
                    AS snapshot_at, \
                (CASE WHEN {pruned} AND jl.final_recorded_at IS NOT NULL \
                      THEN jl.final_arrival_delay_minutes END) AS snapshot_delay_minutes"
    );
    (status, cols)
}

/// The borrowed fields [`apply_leg_snapshots`] reads and fills on a group or
/// shared journey row.
struct LegSnapshotFields<'a> {
    kind: &'a str,
    resolution_status: Option<&'a str>,
    trains_id: Option<i64>,
    snapshot_kept: bool,
    snapshot_delay_minutes: Option<i32>,
    /// The leg's recorded outcome is a cancellation.
    cancelled: bool,
    train_detail: &'a mut Option<crate::data::leg_snapshot::TrainDetail>,
    snapshot_at: &'a mut Option<DateTime<Utc>>,
    delay_minutes: &'a mut Option<i32>,
    delay_basis: &'a mut Option<crate::data::stop_delay::DelayBasis>,
    delay_provisional: &'a mut bool,
}

trait HasLegSnapshot {
    fn leg_snapshot_fields(&mut self) -> LegSnapshotFields<'_>;
}

macro_rules! impl_leg_snapshot {
    ($row:ty) => {
        impl HasLegSnapshot for $row {
            fn leg_snapshot_fields(&mut self) -> LegSnapshotFields<'_> {
                LegSnapshotFields {
                    kind: &self.kind,
                    resolution_status: self.resolution_status.as_deref(),
                    trains_id: self.trains_id,
                    snapshot_kept: self.snapshot_kept,
                    snapshot_delay_minutes: self.snapshot_delay_minutes,
                    cancelled: self.status.as_deref() == Some("cancelled"),
                    train_detail: &mut self.train_detail,
                    snapshot_at: &mut self.snapshot_at,
                    delay_minutes: &mut self.delay_minutes,
                    delay_basis: &mut self.delay_basis,
                    delay_provisional: &mut self.delay_provisional,
                }
            }
        }
    };
}

impl_leg_snapshot!(GroupJourney);
impl_leg_snapshot!(SharedJourney);

/// Fills each row's `train_detail` and `snapshot_at`, and the recorded delay
/// of a train that was pruned: the status came from the query; the delay is
/// put here, after [`apply_public_delays`], which finds nothing for a train
/// that is gone (as `journeys::apply_leg_snapshots` does for the owner's
/// list).
///
/// [`apply_public_delays`]: crate::data::stop_delay::apply_public_delays
fn apply_leg_snapshots<T: HasLegSnapshot>(rows: &mut [T]) {
    use crate::data::leg_snapshot::TrainDetail;
    use crate::data::stop_delay::DelayBasis;
    for row in rows {
        let f = row.leg_snapshot_fields();
        if f.kind == "train" {
            let matched = matches!(f.resolution_status, Some("resolved" | "schedule_matched"));
            if f.trains_id.is_some() {
                *f.train_detail = Some(TrainDetail::Live);
            } else if matched && f.snapshot_kept {
                *f.train_detail = Some(TrainDetail::Snapshot);
            } else if matched {
                *f.train_detail = Some(TrainDetail::Unavailable);
            }
            if f.trains_id.is_none()
                && matched
                // A recorded cancellation is trusted only with evidence the
                // train reached the stop (`leg_arrival`), which a pruned
                // train cannot give, or with the leg's kept copy, which the
                // journey page serves the recorded delay from.
                && (!f.cancelled || f.snapshot_kept)
                && let Some(minutes) = f.snapshot_delay_minutes
            {
                *f.delay_minutes = Some(minutes);
                *f.delay_basis = Some(DelayBasis::Public);
                *f.delay_provisional = false;
            }
        }
        // Only a copy has a date to give.
        *f.snapshot_at = (*f.train_detail == Some(TrainDetail::Snapshot))
            .then(|| f.snapshot_at.unwrap_or_default());
    }
}

/// The `fl` (first leg) and `ll` (last leg) laterals the shared-journey
/// lists name a journey from: the first leg's origin, place and date and
/// the last leg's destination and place, each through
/// [`crate::data::journeys::leg_crs_sql`] and `leg_place_sql`, so a train
/// leg saved without station codes is named by its train's route (DS-144).
fn first_last_legs_sql() -> String {
    use crate::data::journeys::{LegEnd, leg_crs_sql, leg_place_sql};
    let first_origin = leg_crs_sql(LegEnd::Origin, "jl5", "fts", "ftr");
    let first_place = leg_place_sql(LegEnd::Origin, "jl5");
    let last_destination = leg_crs_sql(LegEnd::Destination, "jl4", "lts", "ltr");
    let last_place = leg_place_sql(LegEnd::Destination, "jl4");
    format!(
        "CROSS JOIN LATERAL ( \
             SELECT {first_origin} AS origin_crs, {first_place} AS origin_place, \
                    jl5.service_date \
             FROM journey_legs jl5 \
             LEFT JOIN train_subscriptions fts ON fts.id = jl5.train_subscription_id \
             LEFT JOIN trains ftr ON ftr.id = fts.trains_id \
             WHERE jl5.journey_id = j.id \
             ORDER BY jl5.leg_order LIMIT 1 \
         ) fl \
         CROSS JOIN LATERAL ( \
             SELECT {last_destination} AS destination_crs, \
                    {last_place} AS destination_place \
             FROM journey_legs jl4 \
             LEFT JOIN train_subscriptions lts ON lts.id = jl4.train_subscription_id \
             LEFT JOIN trains ltr ON ltr.id = lts.trains_id \
             WHERE jl4.journey_id = j.id \
             ORDER BY jl4.leg_order DESC LIMIT 1 \
         ) ll"
    )
}

/// `list_group_journeys`'s query, with the first and last legs'
/// ends from [`first_last_legs_sql`], in travel order and capped by
/// [`crate::data::journeys::travel_ranked_journeys_ctes`] (DS-178).
static LIST_GROUP_JOURNEYS_SQL: std::sync::LazyLock<String> = std::sync::LazyLock::new(|| {
    let first_last_legs = first_last_legs_sql();
    let (snap_status, snap_cols) = pruned_leg_sql();
    let leg_cols = summarised_leg_sql();
    let ranked = crate::data::journeys::travel_ranked_journeys_ctes(
        "j.id IN (SELECT gj0.journey_id FROM group_journeys gj0 WHERE gj0.group_id = $1)",
        "$2",
    );
    format!(
        "WITH {ranked} \
         SELECT gj.group_id, gj.journey_id, j.public_id AS journey_public_id, j.custom_name, \
                (SELECT COUNT(*) FROM journey_legs jl2 WHERE jl2.journey_id = j.id) AS leg_count, \
                COALESCE(ts.pin_origin_crs, tr.origin_crs) AS pin_origin_crs, \
                COALESCE(ts.pin_destination_crs, tr.destination_crs) AS pin_destination_crs, \
                COALESCE(so.name, tr.origin_name) AS pin_origin_name, \
                COALESCE(sd.name, tr.destination_name) AS pin_destination_name, \
                COALESCE(ts.pin_scheduled_departure, tr.scheduled_departure) AS pin_scheduled_departure, \
                fl.origin_crs AS first_origin_crs, \
                COALESCE(sfo.name, fl.origin_place) AS first_origin_name, \
                ll.destination_crs AS last_destination_crs, \
                COALESCE(sld.name, ll.destination_place) AS last_destination_name, \
                fl.service_date, ts.resolution_status, \
                tr.train_uid, {snap_status} AS status, cs.delay_minutes, ts.trains_id, \
                gj.added_by, u.name AS added_by_name, u.username AS added_by_username, \
                (tr.calling_points IS NOT NULL OR tr.origin_crs IS NOT NULL) AS timetable_on_row, \
                jl.kind, jl.transit_mode, jl.planned_departure, jl.planned_arrival, \
                {snap_cols}, {leg_cols} \
         FROM recent r \
         JOIN group_journeys gj ON gj.journey_id = r.id AND gj.group_id = $1 \
         JOIN journeys j ON j.id = gj.journey_id \
         JOIN journey_legs jl ON jl.journey_id = j.id \
             AND jl.id = (SELECT jl3.id FROM journey_legs jl3 WHERE jl3.journey_id = j.id \
                          ORDER BY (jl3.kind = 'train') DESC, jl3.leg_order LIMIT 1) \
         {first_last_legs} \
         JOIN users u ON u.id = gj.added_by \
         LEFT JOIN train_subscriptions ts ON ts.id = jl.train_subscription_id \
         LEFT JOIN trains tr ON tr.id = ts.trains_id \
         LEFT JOIN train_current_state cs ON cs.trains_id = ts.trains_id \
         LEFT JOIN stations so ON so.crs = UPPER(COALESCE(ts.pin_origin_crs, tr.origin_crs))::bpchar \
         LEFT JOIN stations sd ON sd.crs = UPPER(COALESCE(ts.pin_destination_crs, tr.destination_crs))::bpchar \
         LEFT JOIN stations sfo ON sfo.crs = UPPER(fl.origin_crs)::bpchar \
         LEFT JOIN stations sld ON sld.crs = UPPER(ll.destination_crs)::bpchar \
         ORDER BY r.position"
    )
});

/// Every journey shared into `group_id`, in travel order (DS-178, as
/// `GET /Journeys/mine`): still to come or under way soonest first, then
/// travelled most recent first, newest journey id on a tie; capped at
/// `MAX_GROUP_LIST_ITEMS` in that order. It was oldest-shared first. No
/// permission check here -- the route's own `require_member` call gates
/// "is the caller even a member," the same split [`list_group_trains`]
/// already uses.
///
/// The first-leg join and the `leg_count` subquery are this function's one
/// real divergence from `list_group_trains` -- see `GroupJourney`'s own
/// doc comment (Judgment Call 2 in this feature's plan) for why.
///
/// The row's leg is the first TRAIN leg, else the first leg (2026-10-20:
/// an untracked Tube or walk leg has no train status for the group row to
/// show, so a journey starting with one is summarised by its first train).
///
/// The first-leg join used to be `jl.leg_order = (SELECT MIN(...))`, NOT
/// `jl.leg_order = 1` -- 2026-09 review finding (Medium): `leg_order`
/// values are assigned once at leg-creation time and never renumbered
/// (`journeys::delete_leg` deletes a leg outright, with no compensating
/// `UPDATE` to the survivors' `leg_order`), so a journey whose original
/// leg 1 was deleted has no row with `leg_order = 1` at all -- a plain
/// `jl.leg_order = 1` INNER JOIN would then match zero rows and silently
/// drop the whole journey from this listing, even though it is still
/// directly readable and still has a first (now `leg_order = 2`, `3`, ...)
/// leg. `MIN(leg_order)` is correct regardless of which specific leg(s)
/// were ever deleted; renumbering `leg_order` on delete was the
/// alternative fix considered and rejected here as the larger, riskier
/// change for the same result -- `leg_order` is never shown to the
/// frontend (only used for `ORDER BY` and this "first leg" join) and
/// nothing else in this codebase assumes it starts at 1 or has no gaps
/// (`owned_next_leg_order` already computes `MAX(leg_order) + 1`, gaps and
/// all).
pub async fn list_group_journeys(pool: &PgPool, group_id: &str) -> Result<Vec<GroupJourney>> {
    let rows: Vec<GroupJourneyRow> = sqlx::query_as(LIST_GROUP_JOURNEYS_SQL.as_str())
        .bind(group_id)
        .bind(MAX_GROUP_LIST_ITEMS)
        .fetch_all(pool)
        .await?;
    let mut items: Vec<GroupJourney> = rows.into_iter().map(GroupJourney::from).collect();
    let now = Utc::now();
    // The Irish board state first, so the leg is judged on it as the page's
    // tracked state is.
    crate::data::irish_trains::attach(pool, &mut items, now).await;
    apply_leg_arrivals(pool, &mut items).await?;
    apply_leg_snapshots(&mut items);
    for item in &mut items {
        item.set_untracked_status_at(now);
    }
    attach_mode_and_phase(pool, &mut items, now).await;
    Ok(items)
}

#[derive(Debug, Clone, sqlx::FromRow)]
struct SharedTrainRow {
    group_id: String,
    group_name: String,
    train_subscription_id: i64,
    train_subscription_public_id: String,
    pin_origin_crs: Option<String>,
    pin_destination_crs: Option<String>,
    pin_origin_name: Option<String>,
    pin_destination_name: Option<String>,
    pin_scheduled_departure: Option<DateTime<Utc>>,
    service_date: chrono::NaiveDate,
    resolution_status: String,
    train_uid: Option<String>,
    status: Option<String>,
    delay_minutes: Option<i32>,
    trains_id: Option<i64>,
    custom_name: Option<String>,
    added_by: String,
    added_by_name: Option<String>,
    added_by_username: Option<String>,
    timetable_on_row: bool,
}

/// One train shared into one group the CALLER is a member of -- `GroupTrain`
/// (the per-group `GET /groups/{id}/trains` shape) plus the two fields that
/// only make sense once rows from several groups land in one list:
/// `group_id`/`group_name`, the "from <group>" attribution
/// `/track/mine` tags each row with.
///
/// Inherits `GroupTrain`'s hard privacy constraint verbatim (spec §4's
/// "Never shown" list): no ticket field, no `notificationsEnabled`, no
/// exact `trackedAt`. This shape is strictly MORE exposed than
/// `GroupTrain` -- it reaches a member without them opening the group at
/// all -- so no future edit may widen it past what the group detail page
/// already shows the same member.
#[derive(Debug, Clone, Serialize, ts_rs::TS)]
#[serde(rename_all = "camelCase")]
pub struct SharedTrain {
    pub group_id: String,
    pub group_name: String,
    // Deprecated (DS-534): use `train_subscription_public_id`.
    pub train_subscription_id: i64,
    // The tracked train's opaque id (`data::public_id`).
    pub train_subscription_public_id: String,
    pub pin_origin_crs: Option<String>,
    pub pin_destination_crs: Option<String>,
    pub pin_origin_name: Option<String>,
    pub pin_destination_name: Option<String>,
    pub pin_scheduled_departure: Option<DateTime<Utc>>,
    pub service_date: chrono::NaiveDate,
    #[ts(as = "crate::ts_values::ResolutionStatus")]
    pub resolution_status: String,
    pub train_uid: Option<String>,
    #[ts(as = "Option<crate::ts_values::JourneyStatus>")]
    pub status: Option<String>,
    /// The delay at the sharer's own stop (their pin destination), against
    /// the public timetable; see `TrackedTrainState::delay_minutes`.
    pub delay_minutes: Option<i32>,
    /// See `TrackedTrainState::delay_basis`.
    pub delay_basis: Option<crate::data::stop_delay::DelayBasis>,
    /// See `TrackedTrainState::delay_provisional`.
    pub delay_provisional: bool,
    #[serde(skip_serializing)]
    #[ts(skip)]
    pub trains_id: Option<i64>,
    #[serde(skip_serializing)]
    #[ts(skip)]
    pub working_delay_minutes: Option<i32>,
    pub custom_name: Option<String>,
    /// Deprecated (DS-534 L12): the account id of the member who added it, present
    /// ONLY when that member is the caller and `null` for everybody else.
    /// Use `addedByMemberId` and `addedByIsMe`. Removed in a later release.
    pub added_by: Option<String>,
    /// The opaque, per-group id of the member who added it
    /// (`group_members.public_id`); `null` when they have since left.
    pub added_by_member_id: Option<String>,
    /// Whether the member who added it is the caller.
    pub added_by_is_me: bool,
    #[serde(skip_serializing)]
    #[ts(skip)]
    pub added_by_user_id: String,
    pub added_by_name: Option<String>,
    /// Same contract as `GroupTrain.added_by_tag`.
    pub added_by_tag: Option<String>,
    /// `serviceMode`/`liveTracking`, from `schedule_services` (see
    /// `TrackedTrainListItem::service`). A train when unknown. Additive
    /// (2026-10-20).
    #[serde(flatten)]
    pub service: crate::data::schedule_services::ServiceModeFields,
    /// Whether the shared `trains` row carries timetable data, internal:
    /// an input to `tracking_phase`.
    #[serde(skip_serializing)]
    #[ts(skip)]
    pub timetable_on_row: bool,
    /// See `TrackedTrainState::tracking_phase`. Derived from the
    /// subscription's resolution and live status and public timetable data
    /// only, so it widens nothing past the "Never shown" list. Additive
    /// (2026-10-20).
    pub tracking_phase: Option<crate::data::tracking_phase::TrackingPhase>,
    /// See `TrackedTrainState::first_report_expected_at`.
    pub first_report_expected_at: Option<DateTime<Utc>>,
    /// Set for an Iarnród Éireann train (`data::irish_trains`): its code
    /// and service date, for the Irish train page; `null` otherwise.
    /// Additive (2026-11-06).
    pub irish_train: Option<crate::data::irish_trains::IrishTrain>,
}

impl crate::data::stop_delay::PublicDelayFields for SharedTrain {
    fn delay_target(&self) -> Option<crate::data::stop_delay::StopDelayTarget> {
        crate::data::stop_delay::target(
            self.trains_id,
            self.train_uid.as_deref(),
            self.service_date,
            self.pin_destination_crs.as_deref(),
            self.working_delay_minutes,
        )
    }

    fn set_public_delay(&mut self, delay: Option<crate::data::stop_delay::StopDelay>) {
        (self.delay_minutes, self.delay_basis, self.delay_provisional) =
            crate::data::stop_delay::split(delay);
    }
}

impl From<SharedTrainRow> for SharedTrain {
    fn from(row: SharedTrainRow) -> Self {
        let added_by = users::MemberDisplay::of(
            row.added_by_name,
            row.added_by_username,
            &row.group_id,
            &row.added_by,
        );
        SharedTrain {
            group_id: row.group_id,
            group_name: row.group_name,
            train_subscription_id: row.train_subscription_id,
            train_subscription_public_id: row.train_subscription_public_id,
            pin_origin_crs: row.pin_origin_crs,
            pin_destination_crs: row.pin_destination_crs,
            pin_origin_name: row.pin_origin_name,
            pin_destination_name: row.pin_destination_name,
            pin_scheduled_departure: row.pin_scheduled_departure,
            service_date: row.service_date,
            resolution_status: row.resolution_status,
            train_uid: row.train_uid,
            status: row.status,
            delay_minutes: row.delay_minutes,
            delay_basis: None,
            delay_provisional: false,
            trains_id: row.trains_id,
            working_delay_minutes: row.delay_minutes,
            custom_name: row.custom_name,
            added_by: None,
            added_by_member_id: None,
            added_by_is_me: false,
            added_by_user_id: row.added_by,
            // Same "name, else username, else nothing -- and never an
            // email" collapse `GroupTrain::from` already applies, via the
            // same `users::MemberDisplay`; see its own comment. This shape
            // is strictly more exposed than `GroupTrain` (it reaches a
            // member without them opening the group at all), so it is the
            // last place that should be laxer about it.
            added_by_name: added_by.label,
            added_by_tag: added_by.tag,
            service: crate::data::schedule_services::ServiceModeFields::default(),
            timetable_on_row: row.timetable_on_row,
            tracking_phase: None,
            first_report_expected_at: None,
            irish_train: None,
        }
    }
}

/// Every train shared into ANY group `user_id` belongs to, EXCLUDING the
/// ones they tracked themselves. This is what lets `/track/mine` show a
/// group-shared train alongside the caller's own tracked trains, tagged
/// with where it came from, instead of hiding it behind
/// `/groups/{id}` -- the whole point of sharing a train being that the
/// people you shared it with actually see it.
///
/// `ts.user_id <> $1` is the deliberate half of that: the caller's OWN
/// subscriptions already occupy a row each in
/// `train_tracking::list_tracked_trains_for_user`'s half of the same list
/// (with their own rename/ticket controls, which a shared row
/// deliberately has none of), and a train they shared into two groups
/// would otherwise render three times on one page. Note the asymmetry
/// this leaves: a train shared WITH the caller is tagged, while one the
/// caller shared OUT carries no group tag on `/track/mine` at all --
/// `TrackedTrainListItem::shared_group_count` is already on that row's
/// wire shape, but nothing on this page renders it today. Tagging the
/// outgoing direction too is a deliberate follow-up, not something this
/// query is hiding.
///
/// One row per (group, train) pair, NOT per train: a train shared into two
/// groups the caller is in is genuinely two attributions, and collapsing
/// that server-side would throw away one of the two group names the page
/// tags the row with. The frontend merges them back into one row carrying
/// both tags.
///
/// No permission check beyond the `group_members me` join, which IS the
/// check: a row can only appear here via a group the caller is currently a
/// member of, so this needs no `get_member_role` gate of its own (and,
/// unlike `list_group_trains`, has no single group id to gate on).
///
/// Ordered newest-shared-first and capped at the same
/// [`MINE_LIST_LIMIT`](crate::data::train_tracking::MINE_LIST_LIMIT) the
/// caller's own half of the list uses -- but note the cap counts (group,
/// train) PAIRS here, where the own half counts trains, so a train shared
/// into three of the caller's groups spends three of the hundred. Those
/// three pairs are NOT ordered together either -- shares into different
/// groups happen at different times -- so at the far edge of the cap a
/// merged row can lose one of its `from <group>` tags, and if every one
/// of a train's pairs falls past the cut, the row itself (ordinary
/// truncation, exactly as the own half drops its 101st train). Accepted
/// rather than solved
/// with a windowed subquery: the same "100 is a round number, not a
/// researched one, revisit when real usage exists" posture
/// `MINE_LIST_LIMIT` itself is documented with, and nothing today is
/// remotely near it. `gt.added_at` is an ordering key
/// only and is never selected into the response (spec §4 forbids exposing
/// a share's exact timestamp), with `gt.train_subscription_id` breaking
/// ties so the order is total and stable across calls.
pub async fn list_shared_trains_for_user(pool: &PgPool, user_id: &str) -> Result<Vec<SharedTrain>> {
    let rows: Vec<SharedTrainRow> = sqlx::query_as(
        "SELECT g.id AS group_id, g.name AS group_name, \
                gt.train_subscription_id, ts.public_id AS train_subscription_public_id, \
                COALESCE(ts.pin_origin_crs, tr.origin_crs) AS pin_origin_crs, \
                COALESCE(ts.pin_destination_crs, tr.destination_crs) AS pin_destination_crs, \
                COALESCE(so.name, tr.origin_name) AS pin_origin_name, \
                COALESCE(sd.name, tr.destination_name) AS pin_destination_name, \
                COALESCE(ts.pin_scheduled_departure, tr.scheduled_departure) \
                    AS pin_scheduled_departure, \
                ts.service_date, ts.resolution_status, \
                tr.train_uid, cs.status, cs.delay_minutes, ts.trains_id, ts.custom_name, \
                gt.added_by, u.name AS added_by_name, u.username AS added_by_username, \
                (tr.calling_points IS NOT NULL OR tr.origin_crs IS NOT NULL) AS timetable_on_row \
         FROM group_members me \
         JOIN groups g ON g.id = me.group_id \
         JOIN group_trains gt ON gt.group_id = g.id \
         JOIN train_subscriptions ts ON ts.id = gt.train_subscription_id \
         JOIN users u ON u.id = gt.added_by \
         LEFT JOIN trains tr ON tr.id = ts.trains_id \
         LEFT JOIN train_current_state cs ON cs.trains_id = ts.trains_id \
         LEFT JOIN stations so ON so.crs = UPPER(COALESCE(ts.pin_origin_crs, tr.origin_crs))::bpchar \
         LEFT JOIN stations sd ON sd.crs = UPPER(COALESCE(ts.pin_destination_crs, tr.destination_crs))::bpchar \
         WHERE me.user_id = $1 AND ts.user_id <> $1 \
         ORDER BY gt.added_at DESC, gt.train_subscription_id DESC \
         LIMIT $2",
    )
    .bind(user_id)
    .bind(crate::data::train_tracking::MINE_LIST_LIMIT)
    .fetch_all(pool)
    .await?;
    let mut items: Vec<SharedTrain> = rows.into_iter().map(SharedTrain::from).collect();
    crate::data::stop_delay::apply_public_delays(pool, &mut items).await?;
    attach_train_states(pool, &mut items, Utc::now()).await;
    Ok(items)
}

#[derive(Debug, Clone, sqlx::FromRow)]
struct SharedJourneyRow {
    group_id: String,
    group_name: String,
    journey_id: i64,
    journey_public_id: String,
    custom_name: Option<String>,
    leg_count: i64,
    pin_origin_crs: Option<String>,
    pin_destination_crs: Option<String>,
    pin_origin_name: Option<String>,
    pin_destination_name: Option<String>,
    pin_scheduled_departure: Option<DateTime<Utc>>,
    first_origin_crs: Option<String>,
    first_origin_name: Option<String>,
    last_destination_crs: Option<String>,
    last_destination_name: Option<String>,
    service_date: chrono::NaiveDate,
    resolution_status: Option<String>,
    train_uid: Option<String>,
    status: Option<String>,
    delay_minutes: Option<i32>,
    trains_id: Option<i64>,
    added_by: String,
    added_by_name: Option<String>,
    added_by_username: Option<String>,
    timetable_on_row: bool,
    kind: String,
    transit_mode: Option<String>,
    planned_departure: Option<DateTime<Utc>>,
    planned_arrival: Option<DateTime<Utc>>,
    snapshot_kept: bool,
    snapshot_at: Option<DateTime<Utc>>,
    snapshot_delay_minutes: Option<i32>,
    leg_id: i64,
    leg_service_date: chrono::NaiveDate,
    sub_service_date: Option<chrono::NaiveDate>,
    leg_origin_crs: Option<String>,
    leg_destination_crs: Option<String>,
    train_completed: bool,
}

/// One journey shared into one group the CALLER is a member of --
/// [`GroupJourney`] plus the two fields that only make sense once rows
/// from several groups land in one list, mirroring [`SharedTrain`]
/// exactly. Not consumed by any frontend page in this phase -- see this
/// feature's plan, Judgment Call 4 -- but built now for parity with
/// `group_trains`'s own route/function set, per spec §6.
#[expect(
    clippy::struct_excessive_bools,
    reason = "a wire response: each flag is an independent fact for the client"
)]
#[derive(Debug, Clone, Serialize, ts_rs::TS)]
#[serde(rename_all = "camelCase")]
pub struct SharedJourney {
    pub group_id: String,
    pub group_name: String,
    // Deprecated (DS-534): use `journey_public_id`.
    pub journey_id: i64,
    // The journey's opaque id.
    pub journey_public_id: String,
    pub custom_name: Option<String>,
    pub leg_count: i64,
    pub pin_origin_crs: Option<String>,
    pub pin_destination_crs: Option<String>,
    pub pin_origin_name: Option<String>,
    pub pin_destination_name: Option<String>,
    pub pin_scheduled_departure: Option<DateTime<Utc>>,
    /// The journey's own ends, for naming it: the first leg's planned
    /// origin and the LAST leg's planned destination (`journey_legs`, not
    /// the first leg's train pin above, which is empty until that leg is
    /// matched and names only that leg). Names via `stations`, `None` when
    /// unresolved. Additive (2026-10-20).
    pub first_origin_crs: Option<String>,
    pub first_origin_name: Option<String>,
    pub last_destination_crs: Option<String>,
    pub last_destination_name: Option<String>,
    pub service_date: chrono::NaiveDate,
    #[ts(as = "Option<crate::ts_values::ResolutionStatus>")]
    pub resolution_status: Option<String>,
    pub train_uid: Option<String>,
    #[ts(as = "Option<crate::ts_values::JourneyStatus>")]
    pub status: Option<String>,
    /// The delay at the sharer's own stop (their pin destination), against
    /// the public timetable; see `TrackedTrainState::delay_minutes`.
    pub delay_minutes: Option<i32>,
    /// See `TrackedTrainState::delay_basis`.
    pub delay_basis: Option<crate::data::stop_delay::DelayBasis>,
    /// See `TrackedTrainState::delay_provisional`.
    pub delay_provisional: bool,
    #[serde(skip_serializing)]
    #[ts(skip)]
    pub trains_id: Option<i64>,
    #[serde(skip_serializing)]
    #[ts(skip)]
    pub working_delay_minutes: Option<i32>,
    /// Deprecated (DS-534 L12): the account id of the member who added it, present
    /// ONLY when that member is the caller and `null` for everybody else.
    /// Use `addedByMemberId` and `addedByIsMe`. Removed in a later release.
    pub added_by: Option<String>,
    /// The opaque, per-group id of the member who added it
    /// (`group_members.public_id`); `null` when they have since left.
    pub added_by_member_id: Option<String>,
    /// Whether the member who added it is the caller.
    pub added_by_is_me: bool,
    #[serde(skip_serializing)]
    #[ts(skip)]
    pub added_by_user_id: String,
    pub added_by_name: Option<String>,
    pub added_by_tag: Option<String>,
    /// `serviceMode`/`liveTracking` of the summarised leg's train, from
    /// `schedule_services`; absent (not `train`) when that leg has no
    /// matched train. Additive (2026-10-20).
    #[serde(flatten)]
    pub service: crate::data::schedule_services::OptionalServiceModeFields,
    /// Whether the leg's `trains` row carries timetable data, internal: an
    /// input to `tracking_phase`.
    #[serde(skip_serializing)]
    #[ts(skip)]
    pub timetable_on_row: bool,
    /// The summarised leg's `trackingPhase` (see
    /// `TrackedTrainState::tracking_phase`); `None` for an open or
    /// untracked leg. Additive (2026-10-20).
    pub tracking_phase: Option<crate::data::tracking_phase::TrackingPhase>,
    /// See `TrackedTrainState::first_report_expected_at`.
    pub first_report_expected_at: Option<DateTime<Utc>>,
    /// The summarised leg's kind: `train` or `untracked`. The row
    /// summarises the journey's first train leg, else its first leg, so
    /// `untracked` means the journey has no train legs. Additive
    /// (2026-10-20).
    #[ts(as = "crate::ts_values::JourneyLegKind")]
    pub kind: String,
    /// The untracked leg's mode (`tube`, `walk`, ...); `None` on a train
    /// leg.
    #[ts(as = "Option<crate::ts_values::TransitMode>")]
    pub transit_mode: Option<String>,
    /// The untracked leg's planned times; `None` on a train leg.
    pub planned_departure: Option<DateTime<Utc>>,
    pub planned_arrival: Option<DateTime<Utc>>,
    /// The untracked leg's clock-only state; `None` on a train leg.
    pub untracked_status: Option<crate::data::journeys::UntrackedStatus>,
    /// Whether the CALLER follows this journey (DS-146,
    /// `journey_follows`); set by the route, `false` here.
    pub following: bool,
    /// Set for an Iarnród Éireann train (`data::irish_trains`): its code
    /// and service date, for the Irish train page; `null` otherwise.
    /// Additive (2026-11-06).
    pub irish_train: Option<crate::data::irish_trains::IrishTrain>,
    /// Where the summarised train leg's detail comes from (additive,
    /// 2026-11-24), as on `GET /Journeys/mine`: `live` while the train's
    /// data is held; `snapshot` once it is pruned but the leg kept its own
    /// copy; `unavailable` when pruned and no copy was kept. `null` for an
    /// open or untracked leg. For `snapshot` and `unavailable` the leg's
    /// recorded outcome, when there is one, fills `status` (`completed` or
    /// `cancelled`) and `delayMinutes`. Only the outcome is read: never the
    /// copy's document.
    pub train_detail: Option<crate::data::leg_snapshot::TrainDetail>,
    /// When the leg's copy was last written; set only with `snapshot`.
    pub snapshot_at: Option<DateTime<Utc>>,
    /// Whether the leg holds a copy, internal: with a missing `trains` row
    /// it makes `train_detail` `snapshot`.
    #[serde(skip_serializing)]
    #[ts(skip)]
    pub snapshot_kept: bool,
    /// The leg's recorded arrival delay when its train was pruned,
    /// internal.
    #[serde(skip_serializing)]
    #[ts(skip)]
    pub snapshot_delay_minutes: Option<i32>,
    /// Whether the passenger has got to the summarised train leg's own
    /// destination (additive, 2026-12-18), judged as on `GET
    /// /Journeys/{id}` (`legs[].arrivedAtDestination`,
    /// `data::leg_arrival`). `delayMinutes` is the delay at that
    /// destination, not at the subscription's pin. `false` for an
    /// untracked leg and one with no matched train or no trusted outcome.
    pub arrived_at_destination: bool,
    /// When the train reported its arrival at the leg's destination, when
    /// known; `null` before it, and for a leg recorded without one.
    pub arrived_at: Option<DateTime<Utc>>,
    /// The service date of the leg the row summarises (additive,
    /// 2026-12-24): the journey's first train leg, else its first leg. For
    /// a leg with a train it is the date that train runs under, which for
    /// one running past midnight is the day it started. `serviceDate` is
    /// the journey's first leg's date, which can be earlier. An earlier
    /// `legServiceDate` alone does not mean the train has finished: check
    /// `status` too. Never `null`, as a journey always has a leg.
    pub leg_service_date: chrono::NaiveDate,
    /// The summarised leg's own ends and ids, internal: what
    /// `data::leg_arrival` judges the leg on.
    #[serde(skip_serializing)]
    #[ts(skip)]
    pub leg: SummarisedLeg,
}

impl crate::data::stop_delay::PublicDelayFields for SharedJourney {
    fn delay_target(&self) -> Option<crate::data::stop_delay::StopDelayTarget> {
        crate::data::stop_delay::target(
            self.trains_id,
            self.train_uid.as_deref(),
            self.leg.lookup_date(),
            self.pin_destination_crs.as_deref(),
            self.working_delay_minutes,
        )
    }

    fn set_public_delay(&mut self, delay: Option<crate::data::stop_delay::StopDelay>) {
        (self.delay_minutes, self.delay_basis, self.delay_provisional) =
            crate::data::stop_delay::split(delay);
    }
}

impl From<SharedJourneyRow> for SharedJourney {
    fn from(row: SharedJourneyRow) -> Self {
        let added_by = users::MemberDisplay::of(
            row.added_by_name,
            row.added_by_username,
            &row.group_id,
            &row.added_by,
        );
        let leg = SummarisedLeg {
            id: row.leg_id,
            service_date: row.leg_service_date,
            subscription_service_date: row.sub_service_date,
            origin_crs: row.leg_origin_crs,
            destination_crs: row.leg_destination_crs,
            train_completed: row.train_completed,
        };
        SharedJourney {
            group_id: row.group_id,
            group_name: row.group_name,
            journey_id: row.journey_id,
            journey_public_id: row.journey_public_id,
            custom_name: row.custom_name,
            leg_count: row.leg_count,
            pin_origin_crs: row.pin_origin_crs,
            pin_destination_crs: row.pin_destination_crs,
            pin_origin_name: row.pin_origin_name,
            pin_destination_name: row.pin_destination_name,
            pin_scheduled_departure: row.pin_scheduled_departure,
            first_origin_crs: row.first_origin_crs,
            first_origin_name: row.first_origin_name,
            last_destination_crs: row.last_destination_crs,
            last_destination_name: row.last_destination_name,
            service_date: row.service_date,
            resolution_status: row.resolution_status,
            train_uid: row.train_uid,
            status: row.status,
            delay_minutes: row.delay_minutes,
            delay_basis: None,
            delay_provisional: false,
            trains_id: row.trains_id,
            working_delay_minutes: row.delay_minutes,
            added_by: None,
            added_by_member_id: None,
            added_by_is_me: false,
            added_by_user_id: row.added_by,
            added_by_name: added_by.label,
            added_by_tag: added_by.tag,
            service: crate::data::schedule_services::OptionalServiceModeFields(None),
            timetable_on_row: row.timetable_on_row,
            tracking_phase: None,
            first_report_expected_at: None,
            irish_train: None,
            kind: row.kind,
            transit_mode: row.transit_mode,
            planned_departure: row.planned_departure,
            planned_arrival: row.planned_arrival,
            untracked_status: None,
            following: false,
            train_detail: None,
            snapshot_at: row.snapshot_at,
            snapshot_kept: row.snapshot_kept,
            snapshot_delay_minutes: row.snapshot_delay_minutes,
            arrived_at_destination: false,
            arrived_at: None,
            leg_service_date: leg.lookup_date(),
            leg,
        }
    }
}

/// The ids of the journeys shared into a group the caller (`$1`) is a
/// member of, as a SQL subquery: the same rule as the group arm of
/// [`crate::data::journeys::journey_readable_by`] and as
/// [`shared_journey_groups`]. The caller excludes its own journeys.
const SHARED_WITH_USER_SQL: &str = "SELECT sgj.journey_id FROM group_journeys sgj \
     JOIN group_members sgm ON sgm.group_id = sgj.group_id AND sgm.user_id = $1";

/// One group a journey reached the caller through (`GET /Journeys/mine`'s
/// `sharedVia`, DS-178): the same attribution a group's own shared row
/// shows (`GroupJourney.addedByName`/`addedByTag`), and no more.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, ts_rs::TS, schemars::JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct SharedVia {
    pub group_id: String,
    pub group_name: String,
    /// The sharer's display name (`users::MemberDisplay`); `None` when no
    /// name is on file, then `added_by_tag` is set.
    pub added_by_name: Option<String>,
    pub added_by_tag: Option<String>,
    pub added_at: DateTime<Utc>,
}

#[derive(Debug, sqlx::FromRow)]
struct SharedViaRow {
    journey_id: i64,
    group_id: String,
    group_name: String,
    added_by: String,
    added_by_name: Option<String>,
    added_by_username: Option<String>,
    added_at: DateTime<Utc>,
}

/// Every journey another member shared into a group `user_id` belongs to,
/// with the groups it came through (newest share first): exactly the
/// journeys `GET /public/groups/shared-journeys` lists, uncapped, keyed by
/// journey id. `GET /Journeys/mine?include=shared` lists these with the
/// caller's own (DS-178).
pub async fn shared_journey_groups(
    pool: &PgPool,
    user_id: &str,
) -> Result<std::collections::HashMap<i64, Vec<SharedVia>>> {
    let rows: Vec<SharedViaRow> = sqlx::query_as(
        "SELECT gj.journey_id, g.id AS group_id, g.name AS group_name, gj.added_by, \
                u.name AS added_by_name, u.username AS added_by_username, gj.added_at \
         FROM group_members me \
         JOIN groups g ON g.id = me.group_id \
         JOIN group_journeys gj ON gj.group_id = g.id \
         JOIN journeys j ON j.id = gj.journey_id \
         JOIN users u ON u.id = gj.added_by \
         WHERE me.user_id = $1 AND j.user_id <> $1 \
         ORDER BY gj.journey_id, gj.added_at DESC, g.id",
    )
    .bind(user_id)
    .fetch_all(pool)
    .await?;
    let mut by_journey: std::collections::HashMap<i64, Vec<SharedVia>> =
        std::collections::HashMap::new();
    for row in rows {
        let added_by = users::MemberDisplay::of(
            row.added_by_name,
            row.added_by_username,
            &row.group_id,
            &row.added_by,
        );
        by_journey
            .entry(row.journey_id)
            .or_default()
            .push(SharedVia {
                group_id: row.group_id,
                group_name: row.group_name,
                added_by_name: added_by.label,
                added_by_tag: added_by.tag,
                added_at: row.added_at,
            });
    }
    Ok(by_journey)
}

/// `list_shared_journeys_for_user`'s query, with the first and last legs'
/// ends from [`first_last_legs_sql`], in travel order and capped by
/// [`crate::data::journeys::travel_ranked_journeys_ctes`] (DS-178).
static LIST_SHARED_JOURNEYS_SQL: std::sync::LazyLock<String> = std::sync::LazyLock::new(|| {
    let first_last_legs = first_last_legs_sql();
    let (snap_status, snap_cols) = pruned_leg_sql();
    let leg_cols = summarised_leg_sql();
    let ranked = crate::data::journeys::travel_ranked_journeys_ctes(
        &format!("j.user_id <> $1 AND j.id IN ({SHARED_WITH_USER_SQL})"),
        "$2",
    );
    format!(
        "WITH {ranked} \
         SELECT g.id AS group_id, g.name AS group_name, \
                gj.journey_id, j.public_id AS journey_public_id, j.custom_name, \
                (SELECT COUNT(*) FROM journey_legs jl2 WHERE jl2.journey_id = j.id) AS leg_count, \
                COALESCE(ts.pin_origin_crs, tr.origin_crs) AS pin_origin_crs, \
                COALESCE(ts.pin_destination_crs, tr.destination_crs) AS pin_destination_crs, \
                COALESCE(so.name, tr.origin_name) AS pin_origin_name, \
                COALESCE(sd.name, tr.destination_name) AS pin_destination_name, \
                COALESCE(ts.pin_scheduled_departure, tr.scheduled_departure) AS pin_scheduled_departure, \
                fl.origin_crs AS first_origin_crs, \
                COALESCE(sfo.name, fl.origin_place) AS first_origin_name, \
                ll.destination_crs AS last_destination_crs, \
                COALESCE(sld.name, ll.destination_place) AS last_destination_name, \
                fl.service_date, ts.resolution_status, \
                tr.train_uid, {snap_status} AS status, cs.delay_minutes, ts.trains_id, \
                gj.added_by, u.name AS added_by_name, u.username AS added_by_username, \
                (tr.calling_points IS NOT NULL OR tr.origin_crs IS NOT NULL) AS timetable_on_row, \
                jl.kind, jl.transit_mode, jl.planned_departure, jl.planned_arrival, \
                {snap_cols}, {leg_cols} \
         FROM recent r \
         JOIN group_journeys gj ON gj.journey_id = r.id \
         JOIN group_members me ON me.group_id = gj.group_id AND me.user_id = $1 \
         JOIN groups g ON g.id = gj.group_id \
         JOIN journeys j ON j.id = gj.journey_id \
         JOIN journey_legs jl ON jl.journey_id = j.id \
             AND jl.id = (SELECT jl3.id FROM journey_legs jl3 WHERE jl3.journey_id = j.id \
                          ORDER BY (jl3.kind = 'train') DESC, jl3.leg_order LIMIT 1) \
         {first_last_legs} \
         JOIN users u ON u.id = gj.added_by \
         LEFT JOIN train_subscriptions ts ON ts.id = jl.train_subscription_id \
         LEFT JOIN trains tr ON tr.id = ts.trains_id \
         LEFT JOIN train_current_state cs ON cs.trains_id = ts.trains_id \
         LEFT JOIN stations so ON so.crs = UPPER(COALESCE(ts.pin_origin_crs, tr.origin_crs))::bpchar \
         LEFT JOIN stations sd ON sd.crs = UPPER(COALESCE(ts.pin_destination_crs, tr.destination_crs))::bpchar \
         LEFT JOIN stations sfo ON sfo.crs = UPPER(fl.origin_crs)::bpchar \
         LEFT JOIN stations sld ON sld.crs = UPPER(ll.destination_crs)::bpchar \
         WHERE j.user_id <> $1 \
         ORDER BY r.position, gj.added_at DESC, gj.group_id"
    )
});

/// Every journey shared into ANY group `user_id` belongs to, EXCLUDING the
/// ones they own themselves, in travel order (DS-178, as `GET
/// /Journeys/mine`; it was newest share first), one row per (group,
/// journey) pair, a journey's rows newest share first. The cap
/// (`MINE_LIST_LIMIT`) counts journeys, not pairs. Otherwise mirrors
/// [`list_shared_trains_for_user`], including its one-row-per-pair reasoning; see
/// that function's own doc comment for the full justification, which
/// applies here unchanged with `journeys`/`group_journeys` in place of
/// `train_subscriptions`/`group_trains`.
///
/// The first-leg join uses `MIN(leg_order)`, not `leg_order = 1` -- same
/// 2026-09 review finding and reasoning as [`list_group_journeys`]'s own
/// doc comment; this query is the second (and only other) place that
/// assumption was made.
pub async fn list_shared_journeys_for_user(
    pool: &PgPool,
    user_id: &str,
) -> Result<Vec<SharedJourney>> {
    let rows: Vec<SharedJourneyRow> = sqlx::query_as(LIST_SHARED_JOURNEYS_SQL.as_str())
        .bind(user_id)
        .bind(crate::data::train_tracking::MINE_LIST_LIMIT)
        .fetch_all(pool)
        .await?;
    let mut items: Vec<SharedJourney> = rows.into_iter().map(SharedJourney::from).collect();
    let now = Utc::now();
    // The Irish board state first, so the leg is judged on it as the page's
    // tracked state is.
    crate::data::irish_trains::attach(pool, &mut items, now).await;
    apply_leg_arrivals(pool, &mut items).await?;
    apply_leg_snapshots(&mut items);
    for item in &mut items {
        item.set_untracked_status_at(now);
    }
    attach_mode_and_phase(pool, &mut items, now).await;
    Ok(items)
}

// ---------------------------------------------------------------------------
// Custom-line group grants (`custom_line_group_grants`). See
// docs/superpowers/specs/2026-09-12-custom-line-group-sharing-design.md and
// docs/superpowers/plans/2026-09-15-custom-line-group-sharing.md.
//
// A grant conveys READ access only, and nothing in this section is ever
// consulted by `custom_lines::update_custom_line`/`delete_custom_line` --
// those remain gated purely on `user_id = caller.id`, exactly as before
// this feature. The read side lives in
// `custom_lines::readable_custom_line_ids`, not here.
// ---------------------------------------------------------------------------

/// Grants `group_id` read access to one of the CALLER'S OWN custom lines.
///
/// Ownership is enforced at the APPLICATION layer, the exact
/// `WHERE id = $1 AND user_id = $2` shape [`add_train_to_group`] already
/// uses for trains and `train_tracking.rs` uses for tickets. This is the
/// deliberate restriction of design §2.3, worth stating plainly: a group's
/// `admin`/`owner` has NO special standing over a custom line they don't
/// own and cannot force a member's private line into the group's shared
/// view. Only the line's own owner can choose to share it.
///
/// Returns `false` if `line_id` doesn't exist or isn't owned by `user_id`
/// -- the route maps both, indistinguishably, to `404` with `get_line`'s
/// own "custom line not found" message, never `403` and never `400`.
///
/// Idempotent: re-granting an already-granted line is a silent no-op
/// (`ON CONFLICT (group_id, line_id) DO NOTHING`), matching
/// [`add_train_to_group`].
///
/// The caller must ALSO be a current member of the group -- that half is
/// the route's `require_member` gate, not this function's job.
///
/// The ownership check and the insert share one transaction, unlike
/// [`add_train_to_group`]'s two separate statements. Not for safety --
/// `custom_lines` has no ownership-transfer path at all, so the check can
/// never become MORE permissive between the two -- but because
/// `custom_line_group_grants.line_id` carries a real FK: an owner deleting
/// the line from a second tab in that window would otherwise turn a clean
/// `404` into an FK-violation `500`.
pub async fn grant_custom_line(
    pool: &PgPool,
    group_id: &str,
    line_id: &str,
    user_id: &str,
) -> Result<bool> {
    let mut tx = pool.begin().await?;
    let owned: Option<(String,)> =
        // `FOR KEY SHARE`, not `FOR UPDATE`: the minimal lock that still
        // blocks a concurrent DELETE of this row (the only race this guard
        // exists for -- under READ COMMITTED a plain transaction would not
        // close the window, since a DELETE committed between the SELECT
        // and the INSERT still raises the FK violation), while leaving the
        // owner free to rename the same line in another tab. It is also
        // exactly the lock the INSERT's own FK check takes a moment later,
        // so the two are self-compatible. Every path that touches both
        // tables takes `custom_lines` first (here, and
        // `delete_custom_line`), and nothing takes them the other way
        // round, so there is no lock cycle to deadlock on.
        sqlx::query_as("SELECT id FROM custom_lines WHERE id = $1 AND user_id = $2 FOR KEY SHARE")
            .bind(line_id)
            .bind(user_id)
            .fetch_optional(&mut *tx)
            .await?;
    if owned.is_none() {
        tx.rollback().await?;
        return Ok(false);
    }

    sqlx::query(
        "INSERT INTO custom_line_group_grants (group_id, line_id, granted_by, granted_at) \
         VALUES ($1, $2, $3, NOW()) \
         ON CONFLICT (group_id, line_id) DO NOTHING",
    )
    .bind(group_id)
    .bind(line_id)
    .bind(user_id)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(true)
}

/// Revokes a grant. `caller_can_manage` should be the route's own
/// already-resolved `GroupRole::can_manage()` -- an `admin`/`owner` may
/// remove ANY grant; anyone else may only remove one THEY granted (design
/// §2.4, identical in shape to [`remove_train_from_group`]).
///
/// Removing a grant never touches `custom_lines` itself: the line, its
/// content and its ownership are completely unaffected, and only the
/// group's VISIBILITY into it changes. Because access is resolved live on
/// every read ([`crate::data::custom_lines::readable_custom_line_ids`]),
/// the revocation takes effect on the very next request with nothing else
/// to invalidate (design §2.5).
///
/// Note the sharer branch checks `granted_by = $3` against the caller's own
/// id and NOT against current group membership, which is what lets a
/// granter who has since left the group still revoke their own grant
/// (design §2.7) -- the route for this deliberately does not
/// `require_member` for exactly that reason.
///
/// Returns `false` if no matching row was deleted (unknown grant, or a
/// non-manager targeting someone else's) -- the route maps that to `404`.
pub async fn remove_custom_line_grant(
    pool: &PgPool,
    group_id: &str,
    line_id: &str,
    user_id: &str,
    caller_can_manage: bool,
) -> Result<bool> {
    let result = if caller_can_manage {
        sqlx::query("DELETE FROM custom_line_group_grants WHERE group_id = $1 AND line_id = $2")
            .bind(group_id)
            .bind(line_id)
            .execute(pool)
            .await?
    } else {
        sqlx::query(
            "DELETE FROM custom_line_group_grants \
             WHERE group_id = $1 AND line_id = $2 AND granted_by = $3",
        )
        .bind(group_id)
        .bind(line_id)
        .bind(user_id)
        .execute(pool)
        .await?
    };
    Ok(result.rows_affected() > 0)
}

#[derive(Debug, Clone, sqlx::FromRow)]
struct GroupCustomLineRow {
    group_id: String,
    line_id: String,
    line_name: String,
    granted_by: String,
    granted_by_name: Option<String>,
    granted_by_username: Option<String>,
}

/// A custom line granted into a group, as `GET /groups/{id}/lines/custom`
/// returns it.
///
/// Deliberately carries only the line's identity and its attribution --
/// no stations, operators, headcode filters or status. Not because those
/// are secret from a granted member (they explicitly are not, design
/// §3.5: full detail or nothing), but because the group page reads them
/// through the ordinary `/lines/{id}` and `GET /Line/{ids}/Status` routes
/// this feature already widened, rather than duplicating a second,
/// parallel status-rendering path into the groups module that would then
/// have to be kept in sync with the first.
#[derive(Debug, Clone, Serialize, ts_rs::TS)]
#[serde(rename_all = "camelCase")]
pub struct GroupCustomLine {
    pub line_id: String,
    pub line_name: String,
    /// Deprecated (DS-534 L12): the account id of the member who shared it, present
    /// ONLY when that member is the caller and `null` for everybody else.
    /// Use `grantedByMemberId` and `grantedByIsMe`. Removed in a later release.
    pub granted_by: Option<String>,
    /// The opaque, per-group id of the member who shared it
    /// (`group_members.public_id`); `null` when they have since left.
    pub granted_by_member_id: Option<String>,
    /// Whether the member who shared it is the caller.
    pub granted_by_is_me: bool,
    #[serde(skip_serializing)]
    #[ts(skip)]
    pub granted_by_user_id: String,
    pub granted_by_name: Option<String>,
    /// Same contract, same derivation, as `GroupTrain.added_by_tag`: set
    /// only when there is no showable name, so a group whose `IdP` can name
    /// nobody still tells its members' shares apart.
    pub granted_by_tag: Option<String>,
}

impl From<GroupCustomLineRow> for GroupCustomLine {
    fn from(row: GroupCustomLineRow) -> Self {
        let granted_by = users::MemberDisplay::of(
            row.granted_by_name,
            row.granted_by_username,
            &row.group_id,
            &row.granted_by,
        );
        GroupCustomLine {
            line_id: row.line_id,
            line_name: row.line_name,
            granted_by: None,
            granted_by_member_id: None,
            granted_by_is_me: false,
            granted_by_user_id: row.granted_by,
            // The sharer's `users.name`, else their `users.username` --
            // never the raw internal user id, and never their email (see
            // `users::MemberDisplay`: attribution shown to a whole group
            // is not the place to reveal one member's email address, and
            // an email-shaped value in either field is declined rather
            // than rendered). Shared with `GroupTrain::from` and the
            // member list via that same helper so none of them can drift
            // on what counts as a usable name -- a blank one doesn't.
            granted_by_name: granted_by.label,
            granted_by_tag: granted_by.tag,
        }
    }
}

/// Every custom line granted into `group_id`, oldest-granted first. No
/// permission check here -- the route's own `require_member` call gates "is
/// the caller even a member", exactly as it does for
/// [`list_group_trains`].
pub async fn list_group_custom_lines(
    pool: &PgPool,
    group_id: &str,
) -> Result<Vec<GroupCustomLine>> {
    let rows: Vec<GroupCustomLineRow> = sqlx::query_as(
        "SELECT g.group_id, g.line_id, cl.name AS line_name, \
                g.granted_by, u.name AS granted_by_name, u.username AS granted_by_username \
         FROM custom_line_group_grants g \
         JOIN custom_lines cl ON cl.id = g.line_id \
         JOIN users u ON u.id = g.granted_by \
         WHERE g.group_id = $1 \
         ORDER BY g.granted_at DESC, g.line_id DESC \
         LIMIT $2",
    )
    .bind(group_id)
    .bind(MAX_GROUP_LIST_ITEMS)
    .fetch_all(pool)
    .await?;
    Ok(rows.into_iter().rev().map(GroupCustomLine::from).collect())
}

#[derive(Debug, Clone, sqlx::FromRow)]
struct SharedCustomLineRow {
    group_id: String,
    group_name: String,
    line_id: String,
    line_name: String,
    granted_by: String,
    granted_by_name: Option<String>,
    granted_by_username: Option<String>,
}

/// One custom line granted into one group the CALLER is a member of --
/// [`GroupCustomLine`] plus the two fields that only make sense once rows
/// from several groups land in one list (`group_id`/`group_name`, the
/// "from <group>" tag the home page renders).
#[derive(Debug, Clone, Serialize, ts_rs::TS)]
#[serde(rename_all = "camelCase")]
pub struct SharedCustomLine {
    pub group_id: String,
    pub group_name: String,
    pub line_id: String,
    pub line_name: String,
    /// Deprecated (DS-534 L12): the account id of the member who shared it, present
    /// ONLY when that member is the caller and `null` for everybody else.
    /// Use `grantedByMemberId` and `grantedByIsMe`. Removed in a later release.
    pub granted_by: Option<String>,
    /// The opaque, per-group id of the member who shared it
    /// (`group_members.public_id`); `null` when they have since left.
    pub granted_by_member_id: Option<String>,
    /// Whether the member who shared it is the caller.
    pub granted_by_is_me: bool,
    #[serde(skip_serializing)]
    #[ts(skip)]
    pub granted_by_user_id: String,
    pub granted_by_name: Option<String>,
    /// Same contract as `GroupCustomLine.granted_by_tag`.
    pub granted_by_tag: Option<String>,
}

impl From<SharedCustomLineRow> for SharedCustomLine {
    fn from(row: SharedCustomLineRow) -> Self {
        let granted_by = users::MemberDisplay::of(
            row.granted_by_name,
            row.granted_by_username,
            &row.group_id,
            &row.granted_by,
        );
        SharedCustomLine {
            group_id: row.group_id,
            group_name: row.group_name,
            line_id: row.line_id,
            line_name: row.line_name,
            granted_by: None,
            granted_by_member_id: None,
            granted_by_is_me: false,
            granted_by_user_id: row.granted_by,
            // Same "name, else username, else nothing -- and never an
            // email" collapse `GroupCustomLine::from` already applies, via
            // the same `users::MemberDisplay`; see its own comment. This
            // shape is strictly more exposed (it reaches a member on the
            // home page without them opening the group at all), so it is
            // the last place that should be laxer about it.
            granted_by_name: granted_by.label,
            granted_by_tag: granted_by.tag,
        }
    }
}

/// Every custom line granted into ANY group `user_id` belongs to,
/// EXCLUDING the ones they own themselves. This is what lets the home page
/// show a group-shared custom line alongside the caller's own pinned
/// lines, tagged with where it came from -- the exact shape (and the exact
/// reasoning) [`list_shared_trains_for_user`] already established for
/// trains.
///
/// `cl.user_id <> $1` is the deliberate half of that, parallel to that
/// function's `ts.user_id <> $1`: the caller's OWN custom lines already
/// reach the home page through `pinned_lines`/`GET /public/lines`, with
/// their own edit controls (which a shared row deliberately has none of),
/// and a line they granted into two groups would otherwise render three
/// times on one page.
///
/// One row per (group, line) pair, NOT per line: a line granted into two
/// groups the caller is in is genuinely two attributions, and collapsing
/// that server-side would throw away one of the two group names the page
/// tags the row with. The frontend merges them back into one row carrying
/// both tags (`frontend/lib/sharedCustomLines.ts`).
///
/// No permission check beyond the `group_members me` join, which IS the
/// check: a row can only appear here via a group the caller is currently a
/// member of, so a non-member simply gets nothing rather than a `404`, and
/// there is no single group id to gate on anyway.
///
/// `granted_at` is an ordering key only and is never selected into the
/// response, with `line_id` breaking ties so the order is total and stable
/// across calls.
pub async fn list_shared_custom_lines_for_user(
    pool: &PgPool,
    user_id: &str,
) -> Result<Vec<SharedCustomLine>> {
    let rows: Vec<SharedCustomLineRow> = sqlx::query_as(
        "SELECT g.id AS group_id, g.name AS group_name, \
                gr.line_id, cl.name AS line_name, \
                gr.granted_by, u.name AS granted_by_name, u.username AS granted_by_username \
         FROM group_members me \
         JOIN groups g ON g.id = me.group_id \
         JOIN custom_line_group_grants gr ON gr.group_id = g.id \
         JOIN custom_lines cl ON cl.id = gr.line_id \
         JOIN users u ON u.id = gr.granted_by \
         WHERE me.user_id = $1 AND cl.user_id <> $1 \
         ORDER BY gr.granted_at DESC, gr.line_id DESC \
         LIMIT $2",
    )
    .bind(user_id)
    .bind(MAX_GROUP_LIST_ITEMS)
    .fetch_all(pool)
    .await?;
    Ok(rows.into_iter().map(SharedCustomLine::from).collect())
}

/// A group a custom line is shared into, as the line's OWNER sees it on
/// their own edit page ("Shared with: Family, Commute Buddies").
#[derive(Debug, Clone, PartialEq, Eq, Serialize, ts_rs::TS, schemars::JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct LineGroupRef {
    pub id: String,
    pub name: String,
}

/// Every group `line_id` is currently granted into, alphabetically --
/// **empty unless `caller_id` owns the line.**
///
/// This is the one query in this module whose output is a description of
/// somebody's group memberships, so the owner-only rule is enforced HERE,
/// in the `EXISTS` clause, and not only by `routes::lines::get_line`
/// calling it behind an `if is_owner`. Both guards say the same thing; a
/// future refactor that loses the caller-side one still cannot make this
/// return anything to a non-owner. That is what satisfies design §3.5's
/// privacy goal: a fellow group member must never learn which OTHER
/// groups the owner has also shared this line into.
///
/// For the owner it deliberately lists EVERY group the line is granted
/// into, including one they have since LEFT (which design §2.7 explicitly
/// allows to keep its grant). Scoping this to the owner's current
/// memberships -- as the design sketched -- would hide a live grant from
/// the one person whose data it is and who is entitled to revoke it
/// (`remove_custom_line_grant`'s granter branch works after they leave,
/// precisely so they can). That would be the real privacy failure, not a
/// protection.
pub async fn groups_shared_with_line(
    pool: &PgPool,
    line_id: &str,
    caller_id: &str,
) -> Result<Vec<LineGroupRef>> {
    let rows: Vec<(String, String)> = sqlx::query_as(
        "SELECT g.id, g.name FROM custom_line_group_grants gr \
         JOIN groups g ON g.id = gr.group_id \
         WHERE gr.line_id = $1 \
           AND EXISTS ( \
             SELECT 1 FROM custom_lines cl \
             WHERE cl.id = gr.line_id AND cl.user_id = $2 \
           ) \
         ORDER BY g.name, g.id",
    )
    .bind(line_id)
    .bind(caller_id)
    .fetch_all(pool)
    .await?;
    Ok(rows
        .into_iter()
        .map(|(id, name)| LineGroupRef { id, name })
        .collect())
}

/// Every group `journey_id` is currently shared into that `caller_id` is
/// still a member of, alphabetically -- **empty unless `caller_id` owns the
/// journey.**
///
/// Same rule as [`groups_shared_with_line`], and for the same reason: the
/// owner-only check is in the query, not only in the route. The member
/// join keeps the list to groups the caller can name and unshare through
/// (`DELETE /groups/{id}/journeys/{journeyId}` needs membership), so it
/// never describes a group the caller is not in. Leaving a group already
/// removes the caller's own shares ([`remove_member`]'s cleanup), so in
/// practice the join drops nothing.
pub async fn groups_journey_shared_with(
    pool: &PgPool,
    journey_id: i64,
    caller_id: &str,
) -> Result<Vec<LineGroupRef>> {
    let rows: Vec<(String, String)> = sqlx::query_as(
        "SELECT g.id, g.name FROM group_journeys gj \
         JOIN groups g ON g.id = gj.group_id \
         JOIN group_members gm ON gm.group_id = gj.group_id AND gm.user_id = $2 \
         WHERE gj.journey_id = $1 \
           AND EXISTS ( \
             SELECT 1 FROM journeys j WHERE j.id = gj.journey_id AND j.user_id = $2 \
           ) \
         ORDER BY g.name, g.id",
    )
    .bind(journey_id)
    .bind(caller_id)
    .fetch_all(pool)
    .await?;
    Ok(rows
        .into_iter()
        .map(|(id, name)| LineGroupRef { id, name })
        .collect())
}

/// A list item that names the member who shared it. The sharer's account id
/// is held in a field that is never serialised; the wire carries the
/// opaque per-group `memberId` and `isMe` instead, filled in by
/// [`attribute_members`] (DS-534 L12). An item that skips that call
/// serialises neither id, so a forgotten call fails safe.
pub trait Attributed {
    /// The group the item was shared into, when the item carries it.
    fn group_id(&self) -> Option<&str>;
    /// The sharer's account id.
    fn sharer_user_id(&self) -> &str;
    /// Records the sharer's opaque id, and whether they are `viewer`.
    fn set_sharer(&mut self, member_id: Option<String>, viewer: &str);
}

impl Attributed for GroupTrain {
    fn group_id(&self) -> Option<&str> {
        None
    }
    fn sharer_user_id(&self) -> &str {
        &self.added_by_user_id
    }
    fn set_sharer(&mut self, member_id: Option<String>, viewer: &str) {
        self.added_by_is_me = self.added_by_user_id == viewer;
        self.added_by = self.added_by_is_me.then(|| viewer.to_string());
        self.added_by_member_id = member_id;
    }
}

impl Attributed for GroupJourney {
    fn group_id(&self) -> Option<&str> {
        None
    }
    fn sharer_user_id(&self) -> &str {
        &self.added_by_user_id
    }
    fn set_sharer(&mut self, member_id: Option<String>, viewer: &str) {
        self.added_by_is_me = self.added_by_user_id == viewer;
        self.added_by = self.added_by_is_me.then(|| viewer.to_string());
        self.added_by_member_id = member_id;
    }
}

impl Attributed for SharedTrain {
    fn group_id(&self) -> Option<&str> {
        Some(self.group_id.as_str())
    }
    fn sharer_user_id(&self) -> &str {
        &self.added_by_user_id
    }
    fn set_sharer(&mut self, member_id: Option<String>, viewer: &str) {
        self.added_by_is_me = self.added_by_user_id == viewer;
        self.added_by = self.added_by_is_me.then(|| viewer.to_string());
        self.added_by_member_id = member_id;
    }
}

impl Attributed for SharedJourney {
    fn group_id(&self) -> Option<&str> {
        Some(self.group_id.as_str())
    }
    fn sharer_user_id(&self) -> &str {
        &self.added_by_user_id
    }
    fn set_sharer(&mut self, member_id: Option<String>, viewer: &str) {
        self.added_by_is_me = self.added_by_user_id == viewer;
        self.added_by = self.added_by_is_me.then(|| viewer.to_string());
        self.added_by_member_id = member_id;
    }
}

impl Attributed for GroupCustomLine {
    fn group_id(&self) -> Option<&str> {
        None
    }
    fn sharer_user_id(&self) -> &str {
        &self.granted_by_user_id
    }
    fn set_sharer(&mut self, member_id: Option<String>, viewer: &str) {
        self.granted_by_is_me = self.granted_by_user_id == viewer;
        self.granted_by = self.granted_by_is_me.then(|| viewer.to_string());
        self.granted_by_member_id = member_id;
    }
}

impl Attributed for SharedCustomLine {
    fn group_id(&self) -> Option<&str> {
        Some(self.group_id.as_str())
    }
    fn sharer_user_id(&self) -> &str {
        &self.granted_by_user_id
    }
    fn set_sharer(&mut self, member_id: Option<String>, viewer: &str) {
        self.granted_by_is_me = self.granted_by_user_id == viewer;
        self.granted_by = self.granted_by_is_me.then(|| viewer.to_string());
        self.granted_by_member_id = member_id;
    }
}

/// Fills each item's sharer attribution for `viewer`: the sharer's opaque
/// per-group member id, whether the sharer is the viewer, and the
/// deprecated account id only when it is the viewer's own. `group_id` is the
/// group of every item that does not carry its own (the group-scoped
/// lists). One query for the whole list.
pub async fn attribute_members<T: Attributed>(
    pool: &PgPool,
    viewer: &str,
    group_id: Option<&str>,
    items: &mut [T],
) -> Result<()> {
    if items.is_empty() {
        return Ok(());
    }
    let group_of = |item: &T| item.group_id().or(group_id).map(str::to_string);
    let mut group_ids: Vec<String> = items.iter().filter_map(&group_of).collect();
    group_ids.sort_unstable();
    group_ids.dedup();
    let mut user_ids: Vec<String> = items
        .iter()
        .map(|item| item.sharer_user_id().to_string())
        .collect();
    user_ids.sort_unstable();
    user_ids.dedup();
    let rows: Vec<(String, String, String)> = sqlx::query_as(
        "SELECT group_id, user_id, public_id FROM group_members \
         WHERE group_id = ANY($1) AND user_id = ANY($2)",
    )
    .bind(&group_ids)
    .bind(&user_ids)
    .fetch_all(pool)
    .await?;
    let ids: std::collections::HashMap<(String, String), String> = rows
        .into_iter()
        .map(|(group, user, public_id)| ((group, user), public_id))
        .collect();
    for item in items.iter_mut() {
        let member_id = group_of(&*item).and_then(|group| {
            ids.get(&(group, item.sharer_user_id().to_string()))
                .cloned()
        });
        item.set_sharer(member_id, viewer);
    }
    Ok(())
}

#[cfg(test)]
#[expect(
    clippy::cast_possible_truncation,
    reason = "test code: casts of small known test values"
)]
mod db_tests {
    use super::*;
    use sqlx::postgres::PgPoolOptions;

    async fn connect() -> PgPool {
        let database_url =
            std::env::var("DATABASE_URL").expect("DATABASE_URL must be set to run this test");
        PgPoolOptions::new()
            .connect(&database_url)
            .await
            .expect("connect to postgres")
    }

    async fn seed_user(pool: &PgPool, id: &str) {
        sqlx::query("INSERT INTO users (id, name) VALUES ($1, $2) ON CONFLICT (id) DO NOTHING")
            .bind(id)
            .bind(id)
            .execute(pool)
            .await
            .expect("seed fixture user");
    }

    async fn cleanup(pool: &PgPool, user_ids: &[&str]) {
        for id in user_ids {
            sqlx::query("DELETE FROM users WHERE id = $1")
                .bind(id)
                .execute(pool)
                .await
                .ok();
        }
    }

    async fn seed_train_subscription(pool: &PgPool, user_id: &str) -> i64 {
        let row: (i64,) = sqlx::query_as(
            "INSERT INTO train_subscriptions \
                (user_id, service_date, pin_origin_crs, pin_scheduled_departure) \
             VALUES ($1, CURRENT_DATE, 'WOK', NOW()) RETURNING id",
        )
        .bind(user_id)
        .fetch_one(pool)
        .await
        .expect("seed a tracked train");
        row.0
    }

    /// A members route's `{member}` segment (DS-534): the member id in
    /// either form (bare 32 hex digits, before ds-core's 20261118130000, or
    /// `m_` and the same digits, after it) names the same member whichever
    /// the column holds, another group's member id and an unknown one name
    /// nobody, and the caller's own account id still works for leaving.
    #[tokio::test]
    #[ignore = "requires a live database; see the plan's Global Constraints for the \
                DATABASE_URL incantation, then run with `cargo test -p api \
                resolve_member_takes_the_bare_and_the_prefixed_member_id -- --ignored --test-threads=1`"]
    async fn resolve_member_takes_the_bare_and_the_prefixed_member_id() {
        let pool = connect().await;
        seed_user(&pool, "TEST-GROUPS-RESOLVE-A").await;
        seed_user(&pool, "TEST-GROUPS-RESOLVE-B").await;
        let group_a = create_group(&pool, "Resolve A", "TEST-GROUPS-RESOLVE-A")
            .await
            .expect("create group A");
        let group_b = create_group(&pool, "Resolve B", "TEST-GROUPS-RESOLVE-B")
            .await
            .expect("create group B");

        let stored: String = sqlx::query_scalar(
            "SELECT public_id FROM group_members WHERE group_id = $1 AND user_id = $2",
        )
        .bind(&group_a)
        .bind("TEST-GROUPS-RESOLVE-A")
        .fetch_one(&pool)
        .await
        .expect("read the stored member id");
        let hex = stored.strip_prefix("m_").unwrap_or(&stored).to_owned();
        assert_eq!(hex.len(), 32, "{stored}");
        let other_stored: String = sqlx::query_scalar(
            "SELECT public_id FROM group_members WHERE group_id = $1 AND user_id = $2",
        )
        .bind(&group_b)
        .bind("TEST-GROUPS-RESOLVE-B")
        .fetch_one(&pool)
        .await
        .expect("read the other group's member id");

        let caller = "TEST-GROUPS-RESOLVE-A";
        for segment in [hex.clone(), format!("m_{hex}")] {
            let found = resolve_member(&pool, &group_a, caller, &segment)
                .await
                .expect("resolve")
                .unwrap_or_else(|| panic!("{segment} names the member"));
            assert_eq!(found.user_id, caller);
            // Responses keep returning whatever the column holds.
            assert_eq!(found.member_id, stored);
        }
        // The caller's own account id (the leaving case).
        let own = resolve_member(&pool, &group_a, caller, caller)
            .await
            .expect("resolve")
            .expect("own account id");
        assert_eq!(own.member_id, stored);
        // Nobody else's account id, another group's member id (either
        // form), and unknown or malformed segments all find nothing.
        let other_hex = other_stored.strip_prefix("m_").unwrap_or(&other_stored);
        let other_prefixed = format!("m_{other_hex}");
        let unknown = format!("m_{}", "0".repeat(32));
        for segment in [
            "TEST-GROUPS-RESOLVE-B",
            other_hex,
            other_prefixed.as_str(),
            unknown.as_str(),
            &"0".repeat(32),
            "m_zz",
            "",
        ] {
            assert!(
                resolve_member(&pool, &group_a, caller, segment)
                    .await
                    .expect("resolve")
                    .is_none(),
                "{segment:?}"
            );
        }

        for group in [&group_a, &group_b] {
            sqlx::query("DELETE FROM groups WHERE id = $1")
                .bind(group)
                .execute(&pool)
                .await
                .ok();
        }
        cleanup(&pool, &["TEST-GROUPS-RESOLVE-A", "TEST-GROUPS-RESOLVE-B"]).await;
    }

    #[tokio::test]
    #[ignore = "requires a live database; see the plan's Global Constraints for the \
                DATABASE_URL incantation, then run with `cargo test -p api \
                create_group_inserts_the_creator_as_a_permanent_owner -- --ignored --test-threads=1`"]
    async fn create_group_inserts_the_creator_as_a_permanent_owner() {
        let pool = connect().await;
        seed_user(&pool, "TEST-GROUPS-CREATE-OWNER").await;

        let group_id = create_group(&pool, "Test Family", "TEST-GROUPS-CREATE-OWNER")
            .await
            .expect("create group");

        let role = get_member_role(&pool, &group_id, "TEST-GROUPS-CREATE-OWNER")
            .await
            .expect("read role")
            .expect("creator should be a member");
        assert_eq!(role, GroupRole::Owner);

        sqlx::query("DELETE FROM groups WHERE id = $1")
            .bind(&group_id)
            .execute(&pool)
            .await
            .ok();
        cleanup(&pool, &["TEST-GROUPS-CREATE-OWNER"]).await;
    }

    #[tokio::test]
    #[ignore = "requires a live database; see the plan's Global Constraints for the \
                DATABASE_URL incantation, then run with `cargo test -p api \
                list_groups_for_user_returns_only_the_callers_own_groups -- --ignored --test-threads=1`"]
    async fn list_groups_for_user_returns_only_the_callers_own_groups() {
        let pool = connect().await;
        seed_user(&pool, "TEST-GROUPS-LIST-A").await;
        seed_user(&pool, "TEST-GROUPS-LIST-B").await;

        let group_a = create_group(&pool, "A's group", "TEST-GROUPS-LIST-A")
            .await
            .expect("create group A");
        let group_b = create_group(&pool, "B's group", "TEST-GROUPS-LIST-B")
            .await
            .expect("create group B");

        let a_groups = list_groups_for_user(&pool, "TEST-GROUPS-LIST-A")
            .await
            .expect("list A's groups");
        assert_eq!(a_groups.len(), 1);
        assert_eq!(a_groups[0].id, group_a);
        assert_eq!(a_groups[0].role, GroupRole::Owner);
        assert_eq!(a_groups[0].member_count, 1);

        sqlx::query("DELETE FROM groups WHERE id = ANY($1)")
            .bind(vec![group_a, group_b])
            .execute(&pool)
            .await
            .ok();
        cleanup(&pool, &["TEST-GROUPS-LIST-A", "TEST-GROUPS-LIST-B"]).await;
    }

    #[tokio::test]
    #[ignore = "requires a live database; see the plan's Global Constraints for the \
                DATABASE_URL incantation, then run with `cargo test -p api \
                get_group_detail_returns_none_for_a_non_member -- --ignored --test-threads=1`"]
    async fn get_group_detail_returns_none_for_a_non_member() {
        let pool = connect().await;
        seed_user(&pool, "TEST-GROUPS-DETAIL-OWNER").await;
        seed_user(&pool, "TEST-GROUPS-DETAIL-OUTSIDER").await;
        let group_id = create_group(&pool, "Detail Test", "TEST-GROUPS-DETAIL-OWNER")
            .await
            .expect("create group");

        let detail = get_group_detail(&pool, &group_id, "TEST-GROUPS-DETAIL-OUTSIDER")
            .await
            .expect("query");
        assert!(detail.is_none());

        let owner_detail = get_group_detail(&pool, &group_id, "TEST-GROUPS-DETAIL-OWNER")
            .await
            .expect("query")
            .expect("owner should see the group");
        assert_eq!(owner_detail.owner_id, "TEST-GROUPS-DETAIL-OWNER");
        assert_eq!(owner_detail.member_count, 1);
        assert_eq!(owner_detail.role, GroupRole::Owner);

        sqlx::query("DELETE FROM groups WHERE id = $1")
            .bind(&group_id)
            .execute(&pool)
            .await
            .ok();
        cleanup(
            &pool,
            &["TEST-GROUPS-DETAIL-OWNER", "TEST-GROUPS-DETAIL-OUTSIDER"],
        )
        .await;
    }

    #[tokio::test]
    #[ignore = "requires a live database; see the plan's Global Constraints for the \
                DATABASE_URL incantation, then run with `cargo test -p api \
                delete_group_cascades_members_and_trains_and_invite_links -- --ignored --test-threads=1`"]
    async fn delete_group_cascades_members_and_trains_and_invite_links() {
        let pool = connect().await;
        seed_user(&pool, "TEST-GROUPS-DELETE-OWNER").await;
        let group_id = create_group(&pool, "Delete Test", "TEST-GROUPS-DELETE-OWNER")
            .await
            .expect("create group");

        // Seed a train_subscriptions row for testing group_trains cascade
        let train_sub_id: (i64,) = sqlx::query_as(
            "INSERT INTO train_subscriptions (user_id, service_date, pin_origin_crs, pin_scheduled_departure) \
             VALUES ($1, CURRENT_DATE, 'WOK', NOW()) \
             RETURNING id",
        )
        .bind("TEST-GROUPS-DELETE-OWNER")
        .fetch_one(&pool)
        .await
        .expect("seed train_subscription");

        // Add a group_trains row
        sqlx::query(
            "INSERT INTO group_trains (group_id, train_subscription_id, added_by, added_at) \
             VALUES ($1, $2, $3, NOW())",
        )
        .bind(&group_id)
        .bind(train_sub_id.0)
        .bind("TEST-GROUPS-DELETE-OWNER")
        .execute(&pool)
        .await
        .expect("add group_trains");

        // Create a group_invite_links row (token is base64-encoded random bytes, using UUID for test)
        let token = crate::auth::generate_session_token();
        sqlx::query(
            "INSERT INTO group_invite_links (token_hash, group_id, created_by, created_at, expires_at) \
             VALUES ($1, $2, $3, NOW(), NOW() + INTERVAL '7 days')",
        )
        .bind(crate::data::unlisted_links::hash_link_token(&token))
        .bind(&group_id)
        .bind("TEST-GROUPS-DELETE-OWNER")
        .execute(&pool)
        .await
        .expect("create group_invite_links");

        // Delete the group
        let deleted = delete_group(&pool, &group_id, "TEST-GROUPS-DELETE-OWNER", None)
            .await
            .expect("delete group");
        assert_eq!(deleted, DeleteGroupOutcome::Deleted);

        // Assert group_members cascaded
        let role = get_member_role(&pool, &group_id, "TEST-GROUPS-DELETE-OWNER")
            .await
            .expect("query");
        assert_eq!(role, None, "group_members row should have cascaded away");

        // Assert group_trains cascaded
        let train_count: (i64,) =
            sqlx::query_as("SELECT COUNT(*) FROM group_trains WHERE group_id = $1")
                .bind(&group_id)
                .fetch_one(&pool)
                .await
                .expect("count group_trains");
        assert_eq!(
            train_count.0, 0,
            "group_trains row should have cascaded away"
        );

        // Assert group_invite_links cascaded
        let link_count: (i64,) =
            sqlx::query_as("SELECT COUNT(*) FROM group_invite_links WHERE group_id = $1")
                .bind(&group_id)
                .fetch_one(&pool)
                .await
                .expect("count group_invite_links");
        assert_eq!(
            link_count.0, 0,
            "group_invite_links row should have cascaded away"
        );

        // Clean up train_subscriptions (cascade removed group_trains, but not train_subscriptions)
        sqlx::query("DELETE FROM train_subscriptions WHERE id = $1")
            .bind(train_sub_id.0)
            .execute(&pool)
            .await
            .ok();

        cleanup(&pool, &["TEST-GROUPS-DELETE-OWNER"]).await;
    }

    #[tokio::test]
    #[ignore = "requires a live database; see the plan's Global Constraints for the \
                DATABASE_URL incantation, then run with `cargo test -p api \
                promote_to_admin_promotes_a_plain_member -- --ignored --test-threads=1`"]
    async fn promote_to_admin_promotes_a_plain_member() {
        let pool = connect().await;
        seed_user(&pool, "TEST-GROUPS-PROMOTE-OWNER").await;
        seed_user(&pool, "TEST-GROUPS-PROMOTE-MEMBER").await;
        let group_id = create_group(&pool, "Promote Test", "TEST-GROUPS-PROMOTE-OWNER")
            .await
            .expect("create group");
        sqlx::query(
            "INSERT INTO group_members (group_id, user_id, role) VALUES ($1, $2, 'member')",
        )
        .bind(&group_id)
        .bind("TEST-GROUPS-PROMOTE-MEMBER")
        .execute(&pool)
        .await
        .expect("seed member");

        let promoted = promote_to_admin(
            &pool,
            &group_id,
            "TEST-GROUPS-PROMOTE-OWNER",
            "TEST-GROUPS-PROMOTE-MEMBER",
        )
        .await
        .expect("promote");
        assert!(promoted);
        let role = get_member_role(&pool, &group_id, "TEST-GROUPS-PROMOTE-MEMBER")
            .await
            .expect("query")
            .expect("still a member");
        assert_eq!(role, GroupRole::Admin);

        sqlx::query("DELETE FROM groups WHERE id = $1")
            .bind(&group_id)
            .execute(&pool)
            .await
            .ok();
        cleanup(
            &pool,
            &["TEST-GROUPS-PROMOTE-OWNER", "TEST-GROUPS-PROMOTE-MEMBER"],
        )
        .await;
    }

    #[tokio::test]
    #[ignore = "requires a live database; see the plan's Global Constraints for the \
                DATABASE_URL incantation, then run with `cargo test -p api \
                promote_to_admin_is_a_noop_against_the_owner_row -- --ignored --test-threads=1`"]
    async fn promote_to_admin_is_a_noop_against_the_owner_row() {
        let pool = connect().await;
        seed_user(&pool, "TEST-GROUPS-PROMOTE-OWNER-2").await;
        let group_id = create_group(&pool, "Promote Owner Test", "TEST-GROUPS-PROMOTE-OWNER-2")
            .await
            .expect("create group");

        // Attempting to "promote" the owner (e.g. a buggy caller replaying
        // an id) must never change their role -- structurally impossible
        // to reach via the real route (Task 7 gates this to owner-only and
        // never targets the caller's own row this way), but this pins the
        // data layer's own defense-in-depth independent of that.
        let promoted = promote_to_admin(
            &pool,
            &group_id,
            "TEST-GROUPS-PROMOTE-OWNER-2",
            "TEST-GROUPS-PROMOTE-OWNER-2",
        )
        .await
        .expect("promote attempt");
        assert!(!promoted);
        let role = get_member_role(&pool, &group_id, "TEST-GROUPS-PROMOTE-OWNER-2")
            .await
            .expect("query")
            .expect("still a member");
        assert_eq!(role, GroupRole::Owner);

        sqlx::query("DELETE FROM groups WHERE id = $1")
            .bind(&group_id)
            .execute(&pool)
            .await
            .ok();
        cleanup(&pool, &["TEST-GROUPS-PROMOTE-OWNER-2"]).await;
    }

    #[tokio::test]
    #[ignore = "requires a live database; see the plan's Global Constraints for the \
                DATABASE_URL incantation, then run with `cargo test -p api \
                demote_to_member_demotes_an_admin -- --ignored --test-threads=1`"]
    async fn demote_to_member_demotes_an_admin() {
        let pool = connect().await;
        seed_user(&pool, "TEST-GROUPS-DEMOTE-OWNER").await;
        seed_user(&pool, "TEST-GROUPS-DEMOTE-ADMIN").await;
        let group_id = create_group(&pool, "Demote Test", "TEST-GROUPS-DEMOTE-OWNER")
            .await
            .expect("create group");
        sqlx::query("INSERT INTO group_members (group_id, user_id, role) VALUES ($1, $2, 'admin')")
            .bind(&group_id)
            .bind("TEST-GROUPS-DEMOTE-ADMIN")
            .execute(&pool)
            .await
            .expect("seed admin");

        let demoted = demote_to_member(
            &pool,
            &group_id,
            "TEST-GROUPS-DEMOTE-OWNER",
            "TEST-GROUPS-DEMOTE-ADMIN",
        )
        .await
        .expect("demote");
        assert!(demoted);
        let role = get_member_role(&pool, &group_id, "TEST-GROUPS-DEMOTE-ADMIN")
            .await
            .expect("query")
            .expect("still a member");
        assert_eq!(
            role,
            GroupRole::Member,
            "a demoted admin stays in the group -- demotion changes their role, it is not a \
             removal"
        );

        sqlx::query("DELETE FROM groups WHERE id = $1")
            .bind(&group_id)
            .execute(&pool)
            .await
            .ok();
        cleanup(
            &pool,
            &["TEST-GROUPS-DEMOTE-OWNER", "TEST-GROUPS-DEMOTE-ADMIN"],
        )
        .await;
    }

    #[tokio::test]
    #[ignore = "requires a live database; see the plan's Global Constraints for the \
                DATABASE_URL incantation, then run with `cargo test -p api \
                demote_to_member_is_a_noop_against_the_owner_row -- --ignored --test-threads=1`"]
    async fn demote_to_member_is_a_noop_against_the_owner_row() {
        let pool = connect().await;
        seed_user(&pool, "TEST-GROUPS-DEMOTE-OWNER-2").await;
        let group_id = create_group(&pool, "Demote Owner Test", "TEST-GROUPS-DEMOTE-OWNER-2")
            .await
            .expect("create group");

        // The counterpart to `promote_to_admin_is_a_noop_against_the_owner_row`,
        // and the more important direction of the two: spec §2.1's
        // "permanent owner" promise means no statement in this crate may
        // ever move the owner row off `'owner'`. The route gates this to
        // owner-only and refuses an owner target outright; this pins the
        // data layer's own defense-in-depth independent of that.
        let demoted = demote_to_member(
            &pool,
            &group_id,
            "TEST-GROUPS-DEMOTE-OWNER-2",
            "TEST-GROUPS-DEMOTE-OWNER-2",
        )
        .await
        .expect("demote attempt");
        assert!(!demoted);
        let role = get_member_role(&pool, &group_id, "TEST-GROUPS-DEMOTE-OWNER-2")
            .await
            .expect("query")
            .expect("still a member");
        assert_eq!(role, GroupRole::Owner);

        sqlx::query("DELETE FROM groups WHERE id = $1")
            .bind(&group_id)
            .execute(&pool)
            .await
            .ok();
        cleanup(&pool, &["TEST-GROUPS-DEMOTE-OWNER-2"]).await;
    }

    #[tokio::test]
    #[ignore = "requires a live database; see the plan's Global Constraints for the \
                DATABASE_URL incantation, then run with `cargo test -p api \
                demote_to_member_is_a_noop_against_a_plain_member -- --ignored --test-threads=1`"]
    async fn demote_to_member_is_a_noop_against_a_plain_member() {
        let pool = connect().await;
        seed_user(&pool, "TEST-GROUPS-DEMOTE-OWNER-3").await;
        seed_user(&pool, "TEST-GROUPS-DEMOTE-PLAIN").await;
        let group_id = create_group(&pool, "Demote Plain Test", "TEST-GROUPS-DEMOTE-OWNER-3")
            .await
            .expect("create group");
        sqlx::query(
            "INSERT INTO group_members (group_id, user_id, role) VALUES ($1, $2, 'member')",
        )
        .bind(&group_id)
        .bind("TEST-GROUPS-DEMOTE-PLAIN")
        .execute(&pool)
        .await
        .expect("seed member");

        // Demoting someone who is already a plain member reports `false`
        // rather than silently "succeeding". The route never actually
        // reaches this call for such a target -- `demote_rejection`
        // answers 409 from the role it already read -- so this is the
        // data layer standing on its own: a direct caller (or the route
        // losing the race between that read and this write) gets an
        // honest "nothing changed" instead of a phantom role change.
        let demoted = demote_to_member(
            &pool,
            &group_id,
            "TEST-GROUPS-DEMOTE-OWNER-3",
            "TEST-GROUPS-DEMOTE-PLAIN",
        )
        .await
        .expect("demote attempt");
        assert!(!demoted);
        let role = get_member_role(&pool, &group_id, "TEST-GROUPS-DEMOTE-PLAIN")
            .await
            .expect("query")
            .expect("still a member");
        assert_eq!(role, GroupRole::Member);

        sqlx::query("DELETE FROM groups WHERE id = $1")
            .bind(&group_id)
            .execute(&pool)
            .await
            .ok();
        cleanup(
            &pool,
            &["TEST-GROUPS-DEMOTE-OWNER-3", "TEST-GROUPS-DEMOTE-PLAIN"],
        )
        .await;
    }

    #[tokio::test]
    #[ignore = "requires a live database; see the plan's Global Constraints for the \
                DATABASE_URL incantation, then run with `cargo test -p api \
                remove_member_returns_not_a_member_for_an_unknown_user -- --ignored --test-threads=1`"]
    async fn remove_member_returns_not_a_member_for_an_unknown_user() {
        let pool = connect().await;
        seed_user(&pool, "TEST-GROUPS-REMOVE-OWNER-1").await;
        let group_id = create_group(&pool, "Remove Test 1", "TEST-GROUPS-REMOVE-OWNER-1")
            .await
            .expect("create group");

        let outcome = remove_member(&pool, &group_id, "TEST-GROUPS-NEVER-A-MEMBER", true)
            .await
            .expect("remove attempt");
        assert_eq!(outcome, RemoveMemberOutcome::NotAMember);

        sqlx::query("DELETE FROM groups WHERE id = $1")
            .bind(&group_id)
            .execute(&pool)
            .await
            .ok();
        cleanup(&pool, &["TEST-GROUPS-REMOVE-OWNER-1"]).await;
    }

    /// Finding #3's own regression test (2026-09-25 Low-severity review):
    /// proves the "can't remove the owner" refusal is enforced by
    /// `remove_member` ITSELF, not only by a pre-check the route happens to
    /// do beforehand. Calling straight into the data layer with
    /// `remover_is_target: false` against an `owner` target -- the shape a
    /// stale route-level check could no longer prevent once its read of the
    /// target's role races a concurrent ownership transfer -- must still be
    /// refused here, atomically, inside the locked transaction.
    #[tokio::test]
    #[ignore = "requires a live database; see the plan's Global Constraints for the \
                DATABASE_URL incantation, then run with `cargo test -p api \
                remove_member_refuses_to_remove_the_owner_even_when_called_directly \
                -- --ignored --test-threads=1`"]
    async fn remove_member_refuses_to_remove_the_owner_even_when_called_directly() {
        let pool = connect().await;
        seed_user(&pool, "TEST-GROUPS-DIRECT-OWNER-1").await;
        let group_id = create_group(&pool, "Direct Owner Test", "TEST-GROUPS-DIRECT-OWNER-1")
            .await
            .expect("create group");

        let outcome = remove_member(&pool, &group_id, "TEST-GROUPS-DIRECT-OWNER-1", false)
            .await
            .expect("remove attempt");
        assert_eq!(outcome, RemoveMemberOutcome::OwnerCannotBeRemoved);

        // The refusal actually refused the write -- the owner is still a
        // member, not merely reported as such.
        let owner_role = get_member_role(&pool, &group_id, "TEST-GROUPS-DIRECT-OWNER-1")
            .await
            .expect("read owner role");
        assert_eq!(owner_role, Some(GroupRole::Owner));

        sqlx::query("DELETE FROM groups WHERE id = $1")
            .bind(&group_id)
            .execute(&pool)
            .await
            .ok();
        cleanup(&pool, &["TEST-GROUPS-DIRECT-OWNER-1"]).await;
    }

    #[tokio::test]
    #[ignore = "requires a live database; see the plan's Global Constraints for the \
                DATABASE_URL incantation, then run with `cargo test -p api \
                remove_member_deletes_a_departed_members_shared_trains_in_the_same_transaction \
                -- --ignored --test-threads=1`"]
    async fn remove_member_deletes_a_departed_members_shared_trains_in_the_same_transaction() {
        let pool = connect().await;
        seed_user(&pool, "TEST-GROUPS-REMOVE-OWNER-2").await;
        seed_user(&pool, "TEST-GROUPS-REMOVE-MEMBER-2").await;
        let group_id = create_group(&pool, "Remove Test 2", "TEST-GROUPS-REMOVE-OWNER-2")
            .await
            .expect("create group");
        sqlx::query(
            "INSERT INTO group_members (group_id, user_id, role) VALUES ($1, $2, 'member')",
        )
        .bind(&group_id)
        .bind("TEST-GROUPS-REMOVE-MEMBER-2")
        .execute(&pool)
        .await
        .expect("seed member");
        let train_id: (i64,) = sqlx::query_as(
            "INSERT INTO train_subscriptions \
                (user_id, service_date, pin_origin_crs, pin_scheduled_departure) \
             VALUES ($1, CURRENT_DATE, 'WOK', NOW()) RETURNING id",
        )
        .bind("TEST-GROUPS-REMOVE-MEMBER-2")
        .fetch_one(&pool)
        .await
        .expect("seed a tracked train for the member");
        sqlx::query(
            "INSERT INTO group_trains (group_id, train_subscription_id, added_by) VALUES ($1, $2, $3)",
        )
        .bind(&group_id)
        .bind(train_id.0)
        .bind("TEST-GROUPS-REMOVE-MEMBER-2")
        .execute(&pool)
        .await
        .expect("share the train into the group");

        let outcome = remove_member(&pool, &group_id, "TEST-GROUPS-REMOVE-MEMBER-2", true)
            .await
            .expect("remove member");
        assert_eq!(outcome, RemoveMemberOutcome::Removed { new_owner: None });

        let remaining_shared: (i64,) =
            sqlx::query_as("SELECT COUNT(*) FROM group_trains WHERE group_id = $1")
                .bind(&group_id)
                .fetch_one(&pool)
                .await
                .expect("count group_trains");
        assert_eq!(
            remaining_shared.0, 0,
            "the departed member's shared train should be pulled"
        );

        sqlx::query("DELETE FROM train_subscriptions WHERE id = $1")
            .bind(train_id.0)
            .execute(&pool)
            .await
            .ok();
        sqlx::query("DELETE FROM groups WHERE id = $1")
            .bind(&group_id)
            .execute(&pool)
            .await
            .ok();
        cleanup(
            &pool,
            &["TEST-GROUPS-REMOVE-OWNER-2", "TEST-GROUPS-REMOVE-MEMBER-2"],
        )
        .await;
    }

    #[tokio::test]
    #[ignore = "requires a live database; see the plan's Global Constraints for the \
                DATABASE_URL incantation, then run with `cargo test -p api \
                remove_member_transfers_ownership_to_the_longest_standing_admin_when_the_owner_leaves \
                -- --ignored --test-threads=1`"]
    async fn remove_member_transfers_ownership_to_the_longest_standing_admin_when_the_owner_leaves()
    {
        let pool = connect().await;
        seed_user(&pool, "TEST-GROUPS-TRANSFER-OWNER").await;
        seed_user(&pool, "TEST-GROUPS-TRANSFER-ADMIN-OLD").await;
        seed_user(&pool, "TEST-GROUPS-TRANSFER-ADMIN-NEW").await;
        let group_id = create_group(&pool, "Transfer Test", "TEST-GROUPS-TRANSFER-OWNER")
            .await
            .expect("create group");
        // Two admins, inserted in a known joined_at order -- the OLDER one
        // must win, not insertion order into this test or role-assignment
        // order.
        sqlx::query(
            "INSERT INTO group_members (group_id, user_id, role, joined_at) \
             VALUES ($1, $2, 'admin', NOW() - INTERVAL '2 days')",
        )
        .bind(&group_id)
        .bind("TEST-GROUPS-TRANSFER-ADMIN-OLD")
        .execute(&pool)
        .await
        .expect("seed older admin");
        sqlx::query(
            "INSERT INTO group_members (group_id, user_id, role, joined_at) \
             VALUES ($1, $2, 'admin', NOW() - INTERVAL '1 day')",
        )
        .bind(&group_id)
        .bind("TEST-GROUPS-TRANSFER-ADMIN-NEW")
        .execute(&pool)
        .await
        .expect("seed newer admin");

        let outcome = remove_member(&pool, &group_id, "TEST-GROUPS-TRANSFER-OWNER", true)
            .await
            .expect("owner leaves");
        assert_eq!(
            outcome,
            RemoveMemberOutcome::Removed {
                new_owner: Some("TEST-GROUPS-TRANSFER-ADMIN-OLD".to_string())
            }
        );
        let new_role = get_member_role(&pool, &group_id, "TEST-GROUPS-TRANSFER-ADMIN-OLD")
            .await
            .expect("query")
            .expect("still a member");
        assert_eq!(new_role, GroupRole::Owner);

        sqlx::query("DELETE FROM groups WHERE id = $1")
            .bind(&group_id)
            .execute(&pool)
            .await
            .ok();
        cleanup(
            &pool,
            &[
                "TEST-GROUPS-TRANSFER-OWNER",
                "TEST-GROUPS-TRANSFER-ADMIN-OLD",
                "TEST-GROUPS-TRANSFER-ADMIN-NEW",
            ],
        )
        .await;
    }

    #[tokio::test]
    #[ignore = "requires a live database; see the plan's Global Constraints for the \
                DATABASE_URL incantation, then run with `cargo test -p api \
                remove_member_transfers_ownership_to_the_longest_standing_member_when_no_admin_exists \
                -- --ignored --test-threads=1`"]
    async fn remove_member_transfers_ownership_to_the_longest_standing_member_when_no_admin_exists()
    {
        let pool = connect().await;
        seed_user(&pool, "TEST-GROUPS-TRANSFER2-OWNER").await;
        seed_user(&pool, "TEST-GROUPS-TRANSFER2-MEMBER").await;
        let group_id = create_group(&pool, "Transfer Test 2", "TEST-GROUPS-TRANSFER2-OWNER")
            .await
            .expect("create group");
        sqlx::query(
            "INSERT INTO group_members (group_id, user_id, role) VALUES ($1, $2, 'member')",
        )
        .bind(&group_id)
        .bind("TEST-GROUPS-TRANSFER2-MEMBER")
        .execute(&pool)
        .await
        .expect("seed member");

        let outcome = remove_member(&pool, &group_id, "TEST-GROUPS-TRANSFER2-OWNER", true)
            .await
            .expect("owner leaves");
        assert_eq!(
            outcome,
            RemoveMemberOutcome::Removed {
                new_owner: Some("TEST-GROUPS-TRANSFER2-MEMBER".to_string())
            }
        );

        sqlx::query("DELETE FROM groups WHERE id = $1")
            .bind(&group_id)
            .execute(&pool)
            .await
            .ok();
        cleanup(
            &pool,
            &[
                "TEST-GROUPS-TRANSFER2-OWNER",
                "TEST-GROUPS-TRANSFER2-MEMBER",
            ],
        )
        .await;
    }

    #[tokio::test]
    #[ignore = "requires a live database; see the plan's Global Constraints for the \
                DATABASE_URL incantation, then run with `cargo test -p api \
                remove_member_deletes_the_whole_group_when_the_sole_owner_leaves_alone -- --ignored --test-threads=1`"]
    async fn remove_member_deletes_the_whole_group_when_the_sole_owner_leaves_alone() {
        let pool = connect().await;
        seed_user(&pool, "TEST-GROUPS-SOLO-OWNER").await;
        let group_id = create_group(&pool, "Solo Test", "TEST-GROUPS-SOLO-OWNER")
            .await
            .expect("create group");

        let outcome = remove_member(&pool, &group_id, "TEST-GROUPS-SOLO-OWNER", true)
            .await
            .expect("owner leaves alone");
        assert_eq!(outcome, RemoveMemberOutcome::GroupDeleted);

        let detail = get_group_detail(&pool, &group_id, "TEST-GROUPS-SOLO-OWNER")
            .await
            .expect("query");
        assert!(detail.is_none(), "the group itself should be gone");

        cleanup(&pool, &["TEST-GROUPS-SOLO-OWNER"]).await;
    }

    #[tokio::test]
    #[ignore = "requires a live database; see the plan's Global Constraints for the \
                DATABASE_URL incantation, then run with `cargo test -p api \
                remove_member_keeping_sole_owner_group_refuses_the_sole_owner -- --ignored --test-threads=1`"]
    async fn remove_member_keeping_sole_owner_group_refuses_the_sole_owner() {
        let pool = connect().await;
        seed_user(&pool, "TEST-GROUPS-KEEP-SOLO").await;
        let group_id = create_group(&pool, "Keep Solo Test", "TEST-GROUPS-KEEP-SOLO")
            .await
            .expect("create group");

        let outcome =
            remove_member_keeping_sole_owner_group(&pool, &group_id, "TEST-GROUPS-KEEP-SOLO", true)
                .await
                .expect("owner leaves alone");
        assert_eq!(outcome, RemoveMemberOutcome::SoleOwnerMustDelete);

        let detail = get_group_detail(&pool, &group_id, "TEST-GROUPS-KEEP-SOLO")
            .await
            .expect("query");
        assert!(detail.is_some(), "the group must survive the refusal");

        cleanup(&pool, &["TEST-GROUPS-KEEP-SOLO"]).await;
    }

    /// Finding #3's own regression test (2026-09-25 review): proves
    /// `remove_member` actually serializes against a concurrent transaction
    /// via the `groups` row lock, rather than racing it.
    ///
    /// Racing two real `tokio::spawn`ed `remove_member` calls and hoping to
    /// land inside the narrow bad-interleave window the finding describes
    /// would be flaky by construction (the window is a handful of
    /// statements wide). Instead this proves the mechanism directly: a
    /// first transaction takes the exact same `SELECT ... FOR UPDATE` lock
    /// `remove_member` now takes and holds it open; a second, real
    /// `remove_member` call for the SAME group is spawned concurrently and
    /// must BLOCK behind it -- confirmed by a short timeout it must NOT
    /// complete within -- resuming only once the holder commits and
    /// releases the lock. Before this fix there was no lock to block on at
    /// all, so this same test would have shown the second call completing
    /// well inside the timeout, free to interleave with the first.
    #[tokio::test]
    #[ignore = "requires a live database; see the plan's Global Constraints for the \
                DATABASE_URL incantation, then run with `cargo test -p api \
                remove_member_serializes_concurrent_calls_via_the_groups_row_lock \
                -- --ignored --test-threads=1`"]
    async fn remove_member_serializes_concurrent_calls_via_the_groups_row_lock() {
        let pool = connect().await;
        seed_user(&pool, "TEST-GROUPS-LOCK-OWNER").await;
        seed_user(&pool, "TEST-GROUPS-LOCK-ADMIN").await;
        let group_id = create_group(&pool, "Lock Test", "TEST-GROUPS-LOCK-OWNER")
            .await
            .expect("create group");
        sqlx::query("INSERT INTO group_members (group_id, user_id, role) VALUES ($1, $2, 'admin')")
            .bind(&group_id)
            .bind("TEST-GROUPS-LOCK-ADMIN")
            .execute(&pool)
            .await
            .expect("seed admin");

        // Holder: takes the same row lock `remove_member` now takes, in its
        // own transaction, and keeps it open (uncommitted) until told to
        // release it below.
        let mut holder_tx = pool.begin().await.expect("begin holder tx");
        sqlx::query("SELECT id FROM groups WHERE id = $1 FOR UPDATE")
            .bind(&group_id)
            .fetch_optional(&mut *holder_tx)
            .await
            .expect("acquire the groups row lock");

        // A real, concurrent `remove_member` call for the SAME group, on a
        // separate connection out of the same pool -- exactly the shape of
        // the owner-leaves-while-their-successor-leaves race the finding
        // describes.
        let pool2 = pool.clone();
        let group_id2 = group_id.clone();
        let mut handle = tokio::spawn(async move {
            remove_member(&pool2, &group_id2, "TEST-GROUPS-LOCK-OWNER", true).await
        });

        let still_running =
            tokio::time::timeout(std::time::Duration::from_millis(300), &mut handle).await;
        assert!(
            still_running.is_err(),
            "remove_member must block behind a concurrent transaction's groups row lock, not \
             proceed to read/write group_members while that lock is still held"
        );

        holder_tx.commit().await.expect("release the lock");

        let outcome = tokio::time::timeout(std::time::Duration::from_secs(5), handle)
            .await
            .expect("remove_member must complete promptly once the lock is released")
            .expect("spawned task panicked")
            .expect("remove_member");
        assert_eq!(
            outcome,
            RemoveMemberOutcome::Removed {
                new_owner: Some("TEST-GROUPS-LOCK-ADMIN".to_string())
            },
            "once unblocked, the call must still complete correctly and transfer ownership"
        );

        sqlx::query("DELETE FROM groups WHERE id = $1")
            .bind(&group_id)
            .execute(&pool)
            .await
            .ok();
        cleanup(&pool, &["TEST-GROUPS-LOCK-OWNER", "TEST-GROUPS-LOCK-ADMIN"]).await;
    }

    #[tokio::test]
    #[ignore = "requires a live database; see the plan's Global Constraints for the \
                DATABASE_URL incantation, then run with `cargo test -p api \
                rotate_invite_link_revokes_the_previous_active_link -- --ignored --test-threads=1`"]
    async fn rotate_invite_link_revokes_the_previous_active_link() {
        let pool = connect().await;
        seed_user(&pool, "TEST-GROUPS-INVITE-OWNER-1").await;
        let group_id = create_group(&pool, "Invite Test 1", "TEST-GROUPS-INVITE-OWNER-1")
            .await
            .expect("create group");

        let first = rotate_invite_link(&pool, &group_id, "TEST-GROUPS-INVITE-OWNER-1")
            .await
            .expect("first rotate");
        let second = rotate_invite_link(&pool, &group_id, "TEST-GROUPS-INVITE-OWNER-1")
            .await
            .expect("second rotate");
        assert_ne!(first.token, second.token);

        let active = get_active_invite_link(&pool, &group_id)
            .await
            .expect("query")
            .expect("should have an active link");
        assert_eq!(active.token, None, "a stored token can never be read back");
        assert!(
            resolve_invite_link(&pool, second.token.as_deref().unwrap())
                .await
                .expect("query")
                .is_some(),
            "the newest link should be active"
        );
        assert_eq!(
            resolve_invite_link(&pool, first.token.as_deref().unwrap())
                .await
                .expect("query"),
            None,
            "only the newest link should be active"
        );

        sqlx::query("DELETE FROM groups WHERE id = $1")
            .bind(&group_id)
            .execute(&pool)
            .await
            .ok();
        cleanup(&pool, &["TEST-GROUPS-INVITE-OWNER-1"]).await;
    }

    #[tokio::test]
    #[ignore = "requires a live database; see the plan's Global Constraints for the \
                DATABASE_URL incantation, then run with `cargo test -p api \
                revoke_invite_link_is_idempotent_and_clears_the_active_link -- --ignored --test-threads=1`"]
    async fn revoke_invite_link_is_idempotent_and_clears_the_active_link() {
        let pool = connect().await;
        seed_user(&pool, "TEST-GROUPS-INVITE-OWNER-2").await;
        let group_id = create_group(&pool, "Invite Test 2", "TEST-GROUPS-INVITE-OWNER-2")
            .await
            .expect("create group");
        rotate_invite_link(&pool, &group_id, "TEST-GROUPS-INVITE-OWNER-2")
            .await
            .expect("rotate");

        assert!(
            revoke_invite_link(&pool, &group_id, "TEST-GROUPS-INVITE-OWNER-2")
                .await
                .expect("first revoke")
        );
        assert!(
            !revoke_invite_link(&pool, &group_id, "TEST-GROUPS-INVITE-OWNER-2")
                .await
                .expect("second revoke is a no-op")
        );
        assert_eq!(
            get_active_invite_link(&pool, &group_id)
                .await
                .expect("query"),
            None
        );

        sqlx::query("DELETE FROM groups WHERE id = $1")
            .bind(&group_id)
            .execute(&pool)
            .await
            .ok();
        cleanup(&pool, &["TEST-GROUPS-INVITE-OWNER-2"]).await;
    }

    #[tokio::test]
    #[ignore = "requires a live database; see the plan's Global Constraints for the \
                DATABASE_URL incantation, then run with `cargo test -p api \
                resolve_invite_link_returns_none_for_an_expired_link -- --ignored --test-threads=1`"]
    async fn resolve_invite_link_returns_none_for_an_expired_link() {
        let pool = connect().await;
        seed_user(&pool, "TEST-GROUPS-JOIN-OWNER-1").await;
        let group_id = create_group(&pool, "Join Test 1", "TEST-GROUPS-JOIN-OWNER-1")
            .await
            .expect("create group");
        let token = "test-expired-token";
        sqlx::query(
            "INSERT INTO group_invite_links (token_hash, group_id, created_by, expires_at) \
             VALUES ($1, $2, $3, NOW() - INTERVAL '1 hour')",
        )
        .bind(crate::data::unlisted_links::hash_link_token(token))
        .bind(&group_id)
        .bind("TEST-GROUPS-JOIN-OWNER-1")
        .execute(&pool)
        .await
        .expect("seed an expired link");

        assert_eq!(
            resolve_invite_link(&pool, token).await.expect("query"),
            None
        );

        sqlx::query("DELETE FROM groups WHERE id = $1")
            .bind(&group_id)
            .execute(&pool)
            .await
            .ok();
        cleanup(&pool, &["TEST-GROUPS-JOIN-OWNER-1"]).await;
    }

    #[tokio::test]
    #[ignore = "requires a live database; see the plan's Global Constraints for the \
                DATABASE_URL incantation, then run with `cargo test -p api \
                resolve_invite_link_returns_none_for_a_revoked_link -- --ignored --test-threads=1`"]
    async fn resolve_invite_link_returns_none_for_a_revoked_link() {
        let pool = connect().await;
        seed_user(&pool, "TEST-GROUPS-JOIN-OWNER-2").await;
        let group_id = create_group(&pool, "Join Test 2", "TEST-GROUPS-JOIN-OWNER-2")
            .await
            .expect("create group");
        let link = rotate_invite_link(&pool, &group_id, "TEST-GROUPS-JOIN-OWNER-2")
            .await
            .expect("rotate");
        revoke_invite_link(&pool, &group_id, "TEST-GROUPS-JOIN-OWNER-2")
            .await
            .expect("revoke");

        assert_eq!(
            resolve_invite_link(&pool, link.token.as_deref().unwrap())
                .await
                .expect("query"),
            None
        );

        sqlx::query("DELETE FROM groups WHERE id = $1")
            .bind(&group_id)
            .execute(&pool)
            .await
            .ok();
        cleanup(&pool, &["TEST-GROUPS-JOIN-OWNER-2"]).await;
    }

    /// L14 (2026-09-26 review): the invite token is stored hashed, and a
    /// member KICKED by an admin/owner can't rejoin with the link they
    /// already saw -- while a member who LEFT voluntarily still can.
    #[tokio::test]
    #[ignore = "requires a live database; run with `cargo test -p api \
                invite_tokens_are_hashed_at_rest_and_a_kicked_member_cannot_rejoin -- --ignored --test-threads=1`"]
    async fn invite_tokens_are_hashed_at_rest_and_a_kicked_member_cannot_rejoin() {
        let pool = connect().await;
        for id in [
            "TEST-GROUPS-L14-OWNER",
            "TEST-GROUPS-L14-KICKED",
            "TEST-GROUPS-L14-LEAVER",
        ] {
            seed_user(&pool, id).await;
        }
        let group_id = create_group(&pool, "L14", "TEST-GROUPS-L14-OWNER")
            .await
            .expect("create group");
        let link = rotate_invite_link(&pool, &group_id, "TEST-GROUPS-L14-OWNER")
            .await
            .expect("rotate");
        let token = link.token.clone().expect("fresh link carries its token");

        let stored: Vec<String> =
            sqlx::query_scalar("SELECT token_hash FROM group_invite_links WHERE group_id = $1")
                .bind(&group_id)
                .fetch_all(&pool)
                .await
                .expect("read stored token");
        assert_eq!(stored, vec![crate::auth::hash_session_token(&token)]);
        assert!(
            !stored.contains(&token),
            "plaintext token must never be stored"
        );

        for joiner in ["TEST-GROUPS-L14-KICKED", "TEST-GROUPS-L14-LEAVER"] {
            assert!(matches!(
                consume_invite_link(&pool, &token, joiner)
                    .await
                    .expect("join"),
                JoinOutcome::Joined(_)
            ));
        }

        // Voluntary leave keeps the link usable -- and rejoining works.
        remove_member(&pool, &group_id, "TEST-GROUPS-L14-LEAVER", true)
            .await
            .expect("leave");
        assert!(matches!(
            consume_invite_link(&pool, &token, "TEST-GROUPS-L14-LEAVER")
                .await
                .expect("rejoin after leaving"),
            JoinOutcome::Joined(_)
        ));

        // A kick revokes the link, so the kicked member can't come back.
        remove_member(&pool, &group_id, "TEST-GROUPS-L14-KICKED", false)
            .await
            .expect("kick");
        assert_eq!(
            consume_invite_link(&pool, &token, "TEST-GROUPS-L14-KICKED")
                .await
                .expect("attempt rejoin"),
            JoinOutcome::InvalidLink
        );
        assert_eq!(
            get_member_role(&pool, &group_id, "TEST-GROUPS-L14-KICKED")
                .await
                .expect("query"),
            None
        );

        sqlx::query("DELETE FROM groups WHERE id = $1")
            .bind(&group_id)
            .execute(&pool)
            .await
            .ok();
        cleanup(
            &pool,
            &[
                "TEST-GROUPS-L14-OWNER",
                "TEST-GROUPS-L14-KICKED",
                "TEST-GROUPS-L14-LEAVER",
            ],
        )
        .await;
    }

    /// L14 residual (2026-10-01 review): a join that has already looked up
    /// its (then valid) link and is waiting on the group lock must be
    /// refused once a concurrent kick -- holding that lock, revoking the
    /// link and deleting the member -- commits. Made deterministic the same
    /// way as `remove_member_serializes_concurrent_calls_via_the_groups_row_lock`:
    /// the kick runs in a held-open transaction on one connection, so its
    /// revocation is invisible to the join's first lookup; the join (on a
    /// second connection) must then block on the lock; only then does the
    /// kick commit. Before the fix the join re-inserted the kicked member.
    #[tokio::test]
    #[ignore = "requires a live database; run with `cargo test -p api \
                a_join_waiting_on_the_group_lock_is_refused_when_a_concurrent_kick_commits \
                -- --ignored --test-threads=1`"]
    async fn a_join_waiting_on_the_group_lock_is_refused_when_a_concurrent_kick_commits() {
        let pool = connect().await;
        let owner = "TEST-GROUPS-L14R-OWNER";
        let kicked = "TEST-GROUPS-L14R-KICKED";
        seed_user(&pool, owner).await;
        seed_user(&pool, kicked).await;
        let group_id = create_group(&pool, "L14 race", owner)
            .await
            .expect("create group");
        let token = rotate_invite_link(&pool, &group_id, owner)
            .await
            .expect("rotate")
            .token
            .expect("fresh link carries its token");
        assert!(matches!(
            consume_invite_link(&pool, &token, kicked)
                .await
                .expect("first join"),
            JoinOutcome::Joined(_)
        ));

        // Connection 1: the kick, applied but not yet committed. It holds
        // the groups row lock from here until commit.
        let mut kick_tx = pool.begin().await.expect("begin kick tx");
        let outcome = remove_member_in_tx(&mut kick_tx, &group_id, kicked, false)
            .await
            .expect("kick");
        assert_eq!(outcome, RemoveMemberOutcome::Removed { new_owner: None });

        // Connection 2: the kicked member re-clicks the link. Its lookup
        // still sees the link as valid (the revocation is uncommitted), so
        // it proceeds to the group lock and must wait there.
        let pool2 = pool.clone();
        let token2 = token.clone();
        let mut join = tokio::spawn(async move {
            consume_invite_link(&pool2, &token2, "TEST-GROUPS-L14R-KICKED").await
        });
        assert!(
            tokio::time::timeout(std::time::Duration::from_millis(300), &mut join)
                .await
                .is_err(),
            "the join must be blocked on the groups row lock the kick holds"
        );

        kick_tx.commit().await.expect("commit the kick");

        let joined = tokio::time::timeout(std::time::Duration::from_secs(5), join)
            .await
            .expect("the join must finish once the lock is released")
            .expect("join task panicked")
            .expect("consume_invite_link");
        assert_eq!(
            joined,
            JoinOutcome::InvalidLink,
            "the link was revoked by the kick that committed while the join waited"
        );
        assert_eq!(
            get_member_role(&pool, &group_id, kicked)
                .await
                .expect("query"),
            None,
            "the kicked member must not have been re-inserted"
        );

        sqlx::query("DELETE FROM groups WHERE id = $1")
            .bind(&group_id)
            .execute(&pool)
            .await
            .ok();
        cleanup(&pool, &[owner, kicked]).await;
    }

    #[tokio::test]
    #[ignore = "requires a live database; see the plan's Global Constraints for the \
                DATABASE_URL incantation, then run with `cargo test -p api \
                consume_invite_link_adds_the_caller_as_a_plain_member_and_is_idempotent \
                -- --ignored --test-threads=1`"]
    async fn consume_invite_link_adds_the_caller_as_a_plain_member_and_is_idempotent() {
        let pool = connect().await;
        seed_user(&pool, "TEST-GROUPS-JOIN-OWNER-3").await;
        seed_user(&pool, "TEST-GROUPS-JOIN-JOINER-3").await;
        let group_id = create_group(&pool, "Join Test 3", "TEST-GROUPS-JOIN-OWNER-3")
            .await
            .expect("create group");
        let link = rotate_invite_link(&pool, &group_id, "TEST-GROUPS-JOIN-OWNER-3")
            .await
            .expect("rotate");

        let joined = consume_invite_link(
            &pool,
            link.token.as_deref().unwrap(),
            "TEST-GROUPS-JOIN-JOINER-3",
        )
        .await
        .expect("consume");
        assert_eq!(joined, JoinOutcome::Joined(group_id.clone()));
        let role = get_member_role(&pool, &group_id, "TEST-GROUPS-JOIN-JOINER-3")
            .await
            .expect("query")
            .expect("should be a member now");
        assert_eq!(role, GroupRole::Member);

        // Re-clicking the same link (double-submit, or the owner's own
        // link) must not error or duplicate the row.
        let joined_again = consume_invite_link(
            &pool,
            link.token.as_deref().unwrap(),
            "TEST-GROUPS-JOIN-JOINER-3",
        )
        .await
        .expect("consume again");
        assert_eq!(joined_again, JoinOutcome::Joined(group_id.clone()));

        sqlx::query("DELETE FROM groups WHERE id = $1")
            .bind(&group_id)
            .execute(&pool)
            .await
            .ok();
        cleanup(
            &pool,
            &["TEST-GROUPS-JOIN-OWNER-3", "TEST-GROUPS-JOIN-JOINER-3"],
        )
        .await;
    }

    #[tokio::test]
    #[ignore = "requires a live database; see the plan's Global Constraints for the \
                DATABASE_URL incantation, then run with `cargo test -p api \
                consume_invite_link_returns_none_for_an_unknown_token -- --ignored --test-threads=1`"]
    async fn consume_invite_link_returns_none_for_an_unknown_token() {
        let pool = connect().await;
        seed_user(&pool, "TEST-GROUPS-JOIN-JOINER-4").await;

        let joined = consume_invite_link(&pool, "not-a-real-token", "TEST-GROUPS-JOIN-JOINER-4")
            .await
            .expect("consume");
        assert_eq!(joined, JoinOutcome::InvalidLink);

        cleanup(&pool, &["TEST-GROUPS-JOIN-JOINER-4"]).await;
    }

    #[tokio::test]
    #[ignore = "requires a live database; see the plan's Global Constraints for the \
                DATABASE_URL incantation, then run with `cargo test -p api \
                add_train_to_group_rejects_a_train_the_caller_does_not_own -- --ignored --test-threads=1`"]
    async fn add_train_to_group_rejects_a_train_the_caller_does_not_own() {
        let pool = connect().await;
        seed_user(&pool, "TEST-GROUPS-ADDTRAIN-OWNER-1").await;
        seed_user(&pool, "TEST-GROUPS-ADDTRAIN-STRANGER-1").await;
        let group_id = create_group(&pool, "Add Train Test 1", "TEST-GROUPS-ADDTRAIN-OWNER-1")
            .await
            .expect("create group");
        let train_id = seed_train_subscription(&pool, "TEST-GROUPS-ADDTRAIN-STRANGER-1").await;

        let added = add_train_to_group(
            &pool,
            &group_id,
            train_id,
            "TEST-GROUPS-ADDTRAIN-OWNER-1", // owns the GROUP, not the train
        )
        .await
        .expect("add attempt");
        assert!(!added);

        sqlx::query("DELETE FROM train_subscriptions WHERE id = $1")
            .bind(train_id)
            .execute(&pool)
            .await
            .ok();
        sqlx::query("DELETE FROM groups WHERE id = $1")
            .bind(&group_id)
            .execute(&pool)
            .await
            .ok();
        cleanup(
            &pool,
            &[
                "TEST-GROUPS-ADDTRAIN-OWNER-1",
                "TEST-GROUPS-ADDTRAIN-STRANGER-1",
            ],
        )
        .await;
    }

    #[tokio::test]
    #[ignore = "requires a live database; see the plan's Global Constraints for the \
                DATABASE_URL incantation, then run with `cargo test -p api \
                add_train_to_group_is_idempotent -- --ignored --test-threads=1`"]
    async fn add_train_to_group_is_idempotent() {
        let pool = connect().await;
        seed_user(&pool, "TEST-GROUPS-ADDTRAIN-OWNER-2").await;
        let group_id = create_group(&pool, "Add Train Test 2", "TEST-GROUPS-ADDTRAIN-OWNER-2")
            .await
            .expect("create group");
        let train_id = seed_train_subscription(&pool, "TEST-GROUPS-ADDTRAIN-OWNER-2").await;

        assert!(
            add_train_to_group(&pool, &group_id, train_id, "TEST-GROUPS-ADDTRAIN-OWNER-2")
                .await
                .expect("first add")
        );
        assert!(
            add_train_to_group(&pool, &group_id, train_id, "TEST-GROUPS-ADDTRAIN-OWNER-2")
                .await
                .expect("second add is a no-op, not an error")
        );
        let count: (i64,) = sqlx::query_as("SELECT COUNT(*) FROM group_trains WHERE group_id = $1")
            .bind(&group_id)
            .fetch_one(&pool)
            .await
            .expect("count");
        assert_eq!(count.0, 1);

        sqlx::query("DELETE FROM train_subscriptions WHERE id = $1")
            .bind(train_id)
            .execute(&pool)
            .await
            .ok();
        sqlx::query("DELETE FROM groups WHERE id = $1")
            .bind(&group_id)
            .execute(&pool)
            .await
            .ok();
        cleanup(&pool, &["TEST-GROUPS-ADDTRAIN-OWNER-2"]).await;
    }

    /// Low finding's own regression test (2026-09-25 review): proves the
    /// mechanism `add_train_to_group`'s ownership-check-then-insert fix now
    /// relies on -- `SELECT ... FOR KEY SHARE` on `train_subscriptions`
    /// actually blocks a concurrent `DELETE` of that same row, closing the
    /// window that used to let a race turn a documented `404` into an
    /// FK-violation `500`.
    ///
    /// Same technique as
    /// `remove_member_serializes_concurrent_calls_via_the_groups_row_lock`:
    /// racing two real concurrent calls and hoping to land inside the
    /// original bug's narrow window would be flaky by construction, so this
    /// proves the lock directly -- a first transaction takes the exact same
    /// `FOR KEY SHARE` lock `add_train_to_group` now takes and holds it
    /// open; a concurrent `DELETE FROM train_subscriptions` for that same
    /// row (the untrack path `add_train_to_group`'s own doc comment names)
    /// must BLOCK behind it, confirmed by a short timeout it must NOT
    /// complete within, resuming only once the holder commits.
    #[tokio::test]
    #[ignore = "requires a live database; run with `DATABASE_URL=... cargo test -p api \
                add_train_to_group_row_lock_blocks_a_concurrent_untrack -- --ignored --test-threads=1`"]
    async fn add_train_to_group_row_lock_blocks_a_concurrent_untrack() {
        let pool = connect().await;
        seed_user(&pool, "TEST-GROUPS-ADDTRAIN-LOCK-OWNER").await;
        let train_id = seed_train_subscription(&pool, "TEST-GROUPS-ADDTRAIN-LOCK-OWNER").await;

        // Holder: takes the same `FOR KEY SHARE` lock `add_train_to_group`
        // now takes, in its own transaction, and keeps it open (uncommitted)
        // until told to release it below.
        let mut holder_tx = pool.begin().await.expect("begin holder tx");
        sqlx::query("SELECT id FROM train_subscriptions WHERE id = $1 FOR KEY SHARE")
            .bind(train_id)
            .fetch_optional(&mut *holder_tx)
            .await
            .expect("acquire the train_subscriptions row lock");

        // A real, concurrent DELETE of that same row -- exactly the
        // concurrent-untrack race `add_train_to_group`'s own doc comment
        // describes -- on a separate connection out of the same pool.
        let pool2 = pool.clone();
        let mut handle = tokio::spawn(async move {
            sqlx::query("DELETE FROM train_subscriptions WHERE id = $1")
                .bind(train_id)
                .execute(&pool2)
                .await
        });

        let still_running =
            tokio::time::timeout(std::time::Duration::from_millis(300), &mut handle).await;
        assert!(
            still_running.is_err(),
            "a concurrent DELETE of the row must block behind the FOR KEY SHARE lock, not \
             proceed while add_train_to_group's own transaction still holds it"
        );

        holder_tx.commit().await.expect("release the lock");

        tokio::time::timeout(std::time::Duration::from_secs(5), handle)
            .await
            .expect("the DELETE must complete promptly once the lock is released")
            .expect("spawned task panicked")
            .expect("delete");

        cleanup(&pool, &["TEST-GROUPS-ADDTRAIN-LOCK-OWNER"]).await;
    }

    #[tokio::test]
    #[ignore = "requires a live database; see the plan's Global Constraints for the \
                DATABASE_URL incantation, then run with `cargo test -p api \
                remove_train_from_group_allows_the_sharer_to_remove_their_own_train -- --ignored --test-threads=1`"]
    async fn remove_train_from_group_allows_the_sharer_to_remove_their_own_train() {
        let pool = connect().await;
        seed_user(&pool, "TEST-GROUPS-REMOVETRAIN-1").await;
        let group_id = create_group(&pool, "Remove Train Test 1", "TEST-GROUPS-REMOVETRAIN-1")
            .await
            .expect("create group");
        let train_id = seed_train_subscription(&pool, "TEST-GROUPS-REMOVETRAIN-1").await;
        add_train_to_group(&pool, &group_id, train_id, "TEST-GROUPS-REMOVETRAIN-1")
            .await
            .expect("add");

        let removed = remove_train_from_group(
            &pool,
            &group_id,
            train_id,
            "TEST-GROUPS-REMOVETRAIN-1",
            false, // plain member, but they ARE the sharer
        )
        .await
        .expect("remove");
        assert!(removed);

        sqlx::query("DELETE FROM train_subscriptions WHERE id = $1")
            .bind(train_id)
            .execute(&pool)
            .await
            .ok();
        sqlx::query("DELETE FROM groups WHERE id = $1")
            .bind(&group_id)
            .execute(&pool)
            .await
            .ok();
        cleanup(&pool, &["TEST-GROUPS-REMOVETRAIN-1"]).await;
    }

    #[tokio::test]
    #[ignore = "requires a live database; see the plan's Global Constraints for the \
                DATABASE_URL incantation, then run with `cargo test -p api \
                remove_train_from_group_denies_a_plain_member_removing_someone_elses_train \
                -- --ignored --test-threads=1`"]
    async fn remove_train_from_group_denies_a_plain_member_removing_someone_elses_train() {
        let pool = connect().await;
        seed_user(&pool, "TEST-GROUPS-REMOVETRAIN-OWNER-2").await;
        seed_user(&pool, "TEST-GROUPS-REMOVETRAIN-SHARER-2").await;
        seed_user(&pool, "TEST-GROUPS-REMOVETRAIN-BYSTANDER-2").await;
        let group_id = create_group(
            &pool,
            "Remove Train Test 2",
            "TEST-GROUPS-REMOVETRAIN-OWNER-2",
        )
        .await
        .expect("create group");
        for member in [
            "TEST-GROUPS-REMOVETRAIN-SHARER-2",
            "TEST-GROUPS-REMOVETRAIN-BYSTANDER-2",
        ] {
            sqlx::query(
                "INSERT INTO group_members (group_id, user_id, role) VALUES ($1, $2, 'member')",
            )
            .bind(&group_id)
            .bind(member)
            .execute(&pool)
            .await
            .expect("seed member");
        }
        let train_id = seed_train_subscription(&pool, "TEST-GROUPS-REMOVETRAIN-SHARER-2").await;
        add_train_to_group(
            &pool,
            &group_id,
            train_id,
            "TEST-GROUPS-REMOVETRAIN-SHARER-2",
        )
        .await
        .expect("add");

        let removed = remove_train_from_group(
            &pool,
            &group_id,
            train_id,
            "TEST-GROUPS-REMOVETRAIN-BYSTANDER-2",
            false, // plain member, NOT the sharer
        )
        .await
        .expect("remove attempt");
        assert!(!removed);

        sqlx::query("DELETE FROM train_subscriptions WHERE id = $1")
            .bind(train_id)
            .execute(&pool)
            .await
            .ok();
        sqlx::query("DELETE FROM groups WHERE id = $1")
            .bind(&group_id)
            .execute(&pool)
            .await
            .ok();
        cleanup(
            &pool,
            &[
                "TEST-GROUPS-REMOVETRAIN-OWNER-2",
                "TEST-GROUPS-REMOVETRAIN-SHARER-2",
                "TEST-GROUPS-REMOVETRAIN-BYSTANDER-2",
            ],
        )
        .await;
    }

    #[tokio::test]
    #[ignore = "requires a live database; see the plan's Global Constraints for the \
                DATABASE_URL incantation, then run with `cargo test -p api \
                remove_train_from_group_allows_an_admin_to_remove_anyones_train -- --ignored --test-threads=1`"]
    async fn remove_train_from_group_allows_an_admin_to_remove_anyones_train() {
        let pool = connect().await;
        seed_user(&pool, "TEST-GROUPS-REMOVETRAIN-OWNER-3").await;
        seed_user(&pool, "TEST-GROUPS-REMOVETRAIN-SHARER-3").await;
        let group_id = create_group(
            &pool,
            "Remove Train Test 3",
            "TEST-GROUPS-REMOVETRAIN-OWNER-3",
        )
        .await
        .expect("create group");
        sqlx::query(
            "INSERT INTO group_members (group_id, user_id, role) VALUES ($1, $2, 'member')",
        )
        .bind(&group_id)
        .bind("TEST-GROUPS-REMOVETRAIN-SHARER-3")
        .execute(&pool)
        .await
        .expect("seed member");
        let train_id = seed_train_subscription(&pool, "TEST-GROUPS-REMOVETRAIN-SHARER-3").await;
        add_train_to_group(
            &pool,
            &group_id,
            train_id,
            "TEST-GROUPS-REMOVETRAIN-SHARER-3",
        )
        .await
        .expect("add");

        let removed = remove_train_from_group(
            &pool,
            &group_id,
            train_id,
            "TEST-GROUPS-REMOVETRAIN-OWNER-3",
            true, // owner, can_manage
        )
        .await
        .expect("remove");
        assert!(removed);

        sqlx::query("DELETE FROM train_subscriptions WHERE id = $1")
            .bind(train_id)
            .execute(&pool)
            .await
            .ok();
        sqlx::query("DELETE FROM groups WHERE id = $1")
            .bind(&group_id)
            .execute(&pool)
            .await
            .ok();
        cleanup(
            &pool,
            &[
                "TEST-GROUPS-REMOVETRAIN-OWNER-3",
                "TEST-GROUPS-REMOVETRAIN-SHARER-3",
            ],
        )
        .await;
    }

    /// DB2-19: a group's train list is capped at `MAX_GROUP_LIST_ITEMS`,
    /// keeping the newest rows and still returning them oldest-first.
    #[tokio::test]
    #[ignore = "requires a live database; run with `DATABASE_URL=... cargo test -p api \
                list_group_trains_is_capped_to_the_newest_rows -- --ignored --test-threads=1`"]
    async fn list_group_trains_is_capped_to_the_newest_rows() {
        let pool = connect().await;
        let owner = "TEST-DB2-19-LIST-CAP";
        cleanup(&pool, &[owner]).await;
        seed_user(&pool, owner).await;
        let group_id = create_group(&pool, "DB2-19 cap", owner)
            .await
            .expect("create group");
        let n = MAX_GROUP_LIST_ITEMS + 3;
        let subs: Vec<i64> = sqlx::query_scalar(
            "INSERT INTO train_subscriptions (user_id, service_date, pin_origin_crs, pin_scheduled_departure) \
             SELECT $1, DATE '2026-09-22', 'WAT', TIMESTAMPTZ '2026-09-22 08:00Z' \
             FROM generate_series(1, $2) RETURNING id",
        )
        .bind(owner)
        .bind(n as i32)
        .fetch_all(&pool)
        .await
        .expect("seed subscriptions");
        let mut subs = subs;
        subs.sort_unstable();
        sqlx::query(
            "INSERT INTO group_trains (group_id, train_subscription_id, added_by, added_at) \
             SELECT $1, sub, $2, TIMESTAMPTZ '2026-09-01 00:00Z' + ord * INTERVAL '1 second' \
             FROM unnest($3::bigint[]) WITH ORDINALITY AS t(sub, ord)",
        )
        .bind(&group_id)
        .bind(owner)
        .bind(&subs)
        .execute(&pool)
        .await
        .expect("share subscriptions");

        let listed: Vec<i64> = list_group_trains(&pool, &group_id)
            .await
            .expect("list")
            .into_iter()
            .map(|t| t.train_subscription_id)
            .collect();
        assert_eq!(listed, subs[3..].to_vec(), "newest rows, oldest-first");

        sqlx::query("DELETE FROM groups WHERE id = $1")
            .bind(&group_id)
            .execute(&pool)
            .await
            .ok();
        sqlx::query("DELETE FROM train_subscriptions WHERE user_id = $1")
            .bind(owner)
            .execute(&pool)
            .await
            .ok();
        cleanup(&pool, &[owner]).await;
    }

    #[tokio::test]
    #[ignore = "requires a live database; see the plan's Global Constraints for the \
                DATABASE_URL incantation, then run with `cargo test -p api \
                list_group_trains_returns_shared_trains_with_attribution -- --ignored --test-threads=1`"]
    async fn list_group_trains_returns_shared_trains_with_attribution() {
        let pool = connect().await;
        seed_user(&pool, "TEST-GROUPS-LISTTRAINS-OWNER").await;
        let group_id = create_group(&pool, "List Trains Test", "TEST-GROUPS-LISTTRAINS-OWNER")
            .await
            .expect("create group");
        let train_id = seed_train_subscription(&pool, "TEST-GROUPS-LISTTRAINS-OWNER").await;
        add_train_to_group(&pool, &group_id, train_id, "TEST-GROUPS-LISTTRAINS-OWNER")
            .await
            .expect("add");

        let trains = list_group_trains(&pool, &group_id).await.expect("list");
        assert_eq!(trains.len(), 1);
        assert_eq!(trains[0].train_subscription_id, train_id);
        assert_eq!(trains[0].added_by_user_id, "TEST-GROUPS-LISTTRAINS-OWNER");
        assert!(trains[0].added_by_name.is_some());

        sqlx::query("DELETE FROM train_subscriptions WHERE id = $1")
            .bind(train_id)
            .execute(&pool)
            .await
            .ok();
        sqlx::query("DELETE FROM groups WHERE id = $1")
            .bind(&group_id)
            .execute(&pool)
            .await
            .ok();
        cleanup(&pool, &["TEST-GROUPS-LISTTRAINS-OWNER"]).await;
    }

    /// DS-124: sharing a train that has a one-leg journey of its own
    /// shares that journey (listed with the group's journeys, not its
    /// trains), and unsharing the train removes that share. The train's
    /// tracked-train row counts the group once.
    #[tokio::test]
    #[ignore = "requires a live database; see the plan's Global Constraints for the \
                DATABASE_URL incantation, then run with `cargo test -p api \
                add_train_to_group_shares_the_trains_own_journey -- --ignored --test-threads=1`"]
    async fn add_train_to_group_shares_the_trains_own_journey() {
        let pool = connect().await;
        let owner = "TEST-GROUPS-DS124-OWNER";
        let member = "TEST-GROUPS-DS124-MEMBER";
        seed_user(&pool, owner).await;
        seed_user(&pool, member).await;
        let group_id = create_group(&pool, "DS-124", owner)
            .await
            .expect("create group");
        // A plain member, so the refusals below are about whose train it
        // is, not about membership.
        sqlx::query(
            "INSERT INTO group_members (group_id, user_id, role) VALUES ($1, $2, 'member')",
        )
        .bind(&group_id)
        .bind(member)
        .execute(&pool)
        .await
        .expect("add member");
        let tracking_id = seed_train_subscription(&pool, owner).await;
        let journey_id: i64 =
            sqlx::query_scalar("INSERT INTO journeys (user_id) VALUES ($1) RETURNING id")
                .bind(owner)
                .fetch_one(&pool)
                .await
                .expect("seed journey");
        sqlx::query(
            "INSERT INTO journey_legs \
                 (journey_id, leg_order, service_date, train_subscription_id, match_mode) \
             VALUES ($1, 1, CURRENT_DATE, $2, 'manual')",
        )
        .bind(journey_id)
        .bind(tracking_id)
        .execute(&pool)
        .await
        .expect("the train's own journey");

        assert!(
            !add_train_to_group(&pool, &group_id, tracking_id, member)
                .await
                .expect("someone else's train")
        );
        assert!(
            add_train_to_group(&pool, &group_id, tracking_id, owner)
                .await
                .expect("share")
        );
        assert!(
            list_group_trains(&pool, &group_id)
                .await
                .expect("list trains")
                .is_empty()
        );
        let journeys = list_group_journeys(&pool, &group_id)
            .await
            .expect("list journeys");
        assert_eq!(
            journeys.iter().map(|j| j.journey_id).collect::<Vec<_>>(),
            vec![journey_id]
        );
        let listed = crate::data::train_tracking::list_tracked_trains_for_user(&pool, owner)
            .await
            .expect("list tracked trains");
        let row = listed
            .iter()
            .find(|row| row.id == tracking_id)
            .expect("listed");
        assert_eq!(row.shared_group_count, 1);
        assert_eq!(row.single_leg_journey_ids, vec![journey_id]);

        assert!(
            !remove_train_from_group(&pool, &group_id, tracking_id, member, false)
                .await
                .expect("a plain member who did not share it")
        );
        assert!(
            remove_train_from_group(&pool, &group_id, tracking_id, owner, false)
                .await
                .expect("unshare")
        );
        assert!(
            list_group_journeys(&pool, &group_id)
                .await
                .expect("list journeys")
                .is_empty()
        );

        sqlx::query("DELETE FROM journeys WHERE id = $1")
            .bind(journey_id)
            .execute(&pool)
            .await
            .ok();
        sqlx::query("DELETE FROM train_subscriptions WHERE id = $1")
            .bind(tracking_id)
            .execute(&pool)
            .await
            .ok();
        sqlx::query("DELETE FROM groups WHERE id = $1")
            .bind(&group_id)
            .execute(&pool)
            .await
            .ok();
        cleanup(&pool, &[owner, member]).await;
    }

    async fn seed_journey(pool: &PgPool, user_id: &str) -> i64 {
        let journey_id: (i64,) = sqlx::query_as(
            "INSERT INTO journeys (user_id, custom_name) VALUES ($1, NULL) RETURNING id",
        )
        .bind(user_id)
        .fetch_one(pool)
        .await
        .expect("seed a journey");
        sqlx::query(
            "INSERT INTO journey_legs \
                (journey_id, leg_order, origin_crs, destination_crs, service_date, match_mode) \
             VALUES ($1, 1, 'WOK', 'WAT', CURRENT_DATE, 'manual')",
        )
        .bind(journey_id.0)
        .execute(pool)
        .await
        .expect("seed a journey leg");
        journey_id.0
    }

    #[tokio::test]
    #[ignore = "requires a live database; see the plan's Global Constraints for the \
                DATABASE_URL incantation, then run with `cargo test -p api \
                add_journey_to_group_rejects_a_journey_the_caller_does_not_own -- --ignored --test-threads=1`"]
    async fn add_journey_to_group_rejects_a_journey_the_caller_does_not_own() {
        let pool = connect().await;
        seed_user(&pool, "TEST-GROUPS-ADDJOURNEY-OWNER-1").await;
        seed_user(&pool, "TEST-GROUPS-ADDJOURNEY-STRANGER-1").await;
        let group_id = create_group(
            &pool,
            "Add Journey Test 1",
            "TEST-GROUPS-ADDJOURNEY-OWNER-1",
        )
        .await
        .expect("create group");
        let journey_id = seed_journey(&pool, "TEST-GROUPS-ADDJOURNEY-STRANGER-1").await;

        let added = add_journey_to_group(
            &pool,
            &group_id,
            journey_id,
            "TEST-GROUPS-ADDJOURNEY-OWNER-1", // owns the GROUP, not the journey
        )
        .await
        .expect("add attempt");
        assert!(!added);

        sqlx::query("DELETE FROM journeys WHERE id = $1")
            .bind(journey_id)
            .execute(&pool)
            .await
            .ok();
        sqlx::query("DELETE FROM groups WHERE id = $1")
            .bind(&group_id)
            .execute(&pool)
            .await
            .ok();
        cleanup(
            &pool,
            &[
                "TEST-GROUPS-ADDJOURNEY-OWNER-1",
                "TEST-GROUPS-ADDJOURNEY-STRANGER-1",
            ],
        )
        .await;
    }

    #[tokio::test]
    #[ignore = "requires a live database; see the plan's Global Constraints for the \
                DATABASE_URL incantation, then run with `cargo test -p api \
                add_journey_to_group_is_idempotent -- --ignored --test-threads=1`"]
    async fn add_journey_to_group_is_idempotent() {
        let pool = connect().await;
        seed_user(&pool, "TEST-GROUPS-ADDJOURNEY-OWNER-2").await;
        let group_id = create_group(
            &pool,
            "Add Journey Test 2",
            "TEST-GROUPS-ADDJOURNEY-OWNER-2",
        )
        .await
        .expect("create group");
        let journey_id = seed_journey(&pool, "TEST-GROUPS-ADDJOURNEY-OWNER-2").await;

        assert!(
            add_journey_to_group(
                &pool,
                &group_id,
                journey_id,
                "TEST-GROUPS-ADDJOURNEY-OWNER-2"
            )
            .await
            .expect("first add")
        );
        assert!(
            add_journey_to_group(
                &pool,
                &group_id,
                journey_id,
                "TEST-GROUPS-ADDJOURNEY-OWNER-2"
            )
            .await
            .expect("second add is a no-op, not an error")
        );
        let count: (i64,) =
            sqlx::query_as("SELECT COUNT(*) FROM group_journeys WHERE group_id = $1")
                .bind(&group_id)
                .fetch_one(&pool)
                .await
                .expect("count");
        assert_eq!(count.0, 1);

        sqlx::query("DELETE FROM journeys WHERE id = $1")
            .bind(journey_id)
            .execute(&pool)
            .await
            .ok();
        sqlx::query("DELETE FROM groups WHERE id = $1")
            .bind(&group_id)
            .execute(&pool)
            .await
            .ok();
        cleanup(&pool, &["TEST-GROUPS-ADDJOURNEY-OWNER-2"]).await;
    }

    /// `add_journey_to_group`'s own counterpart to
    /// `add_train_to_group_row_lock_blocks_a_concurrent_untrack` -- same
    /// mechanism, same reasoning, now proven against `journeys` and the
    /// `group_journeys.journey_id` FK instead.
    #[tokio::test]
    #[ignore = "requires a live database; run with `DATABASE_URL=... cargo test -p api \
                add_journey_to_group_row_lock_blocks_a_concurrent_delete -- --ignored --test-threads=1`"]
    async fn add_journey_to_group_row_lock_blocks_a_concurrent_delete() {
        let pool = connect().await;
        seed_user(&pool, "TEST-GROUPS-ADDJOURNEY-LOCK-OWNER").await;
        let journey_id = seed_journey(&pool, "TEST-GROUPS-ADDJOURNEY-LOCK-OWNER").await;

        let mut holder_tx = pool.begin().await.expect("begin holder tx");
        sqlx::query("SELECT id FROM journeys WHERE id = $1 FOR KEY SHARE")
            .bind(journey_id)
            .fetch_optional(&mut *holder_tx)
            .await
            .expect("acquire the journeys row lock");

        let pool2 = pool.clone();
        let mut handle = tokio::spawn(async move {
            sqlx::query("DELETE FROM journeys WHERE id = $1")
                .bind(journey_id)
                .execute(&pool2)
                .await
        });

        let still_running =
            tokio::time::timeout(std::time::Duration::from_millis(300), &mut handle).await;
        assert!(
            still_running.is_err(),
            "a concurrent DELETE of the row must block behind the FOR KEY SHARE lock, not \
             proceed while add_journey_to_group's own transaction still holds it"
        );

        holder_tx.commit().await.expect("release the lock");

        tokio::time::timeout(std::time::Duration::from_secs(5), handle)
            .await
            .expect("the DELETE must complete promptly once the lock is released")
            .expect("spawned task panicked")
            .expect("delete");

        cleanup(&pool, &["TEST-GROUPS-ADDJOURNEY-LOCK-OWNER"]).await;
    }

    /// A share racing a kick: the route's membership check passed, then
    /// `remove_member` (holding the `groups` row `FOR UPDATE`) removes the
    /// sharer. The share must wait for the removal and then refuse, rather
    /// than insert a share attributed to a non-member that nobody but a
    /// manager could remove. Covers both share paths, and a plain
    /// non-member, who must be refused even with a journey of their own.
    #[tokio::test]
    #[ignore = "requires a live database; run with `DATABASE_URL=... cargo test -p api \
                add_to_group_rechecks_membership_under_the_group_lock -- --ignored --test-threads=1`"]
    async fn add_to_group_rechecks_membership_under_the_group_lock() {
        let owner = "TEST-GROUPS-SHARE-KICK-OWNER";
        let member = "TEST-GROUPS-SHARE-KICK-MEMBER";
        let stranger = "TEST-GROUPS-SHARE-KICK-STRANGER";
        let pool = connect().await;
        for user in [owner, member, stranger] {
            seed_user(&pool, user).await;
        }
        let group_id = create_group(&pool, "Share Kick Test", owner)
            .await
            .expect("create group");
        sqlx::query(
            "INSERT INTO group_members (group_id, user_id, role) VALUES ($1, $2, 'member')",
        )
        .bind(&group_id)
        .bind(member)
        .execute(&pool)
        .await
        .expect("add member");
        let journey_id = seed_journey(&pool, member).await;
        let train_id = seed_train_subscription(&pool, member).await;
        let stranger_journey = seed_journey(&pool, stranger).await;

        assert!(
            !add_journey_to_group(&pool, &group_id, stranger_journey, stranger)
                .await
                .expect("stranger add"),
            "a non-member must not share into the group, even their own journey"
        );

        let mut kick = pool.begin().await.expect("begin kick tx");
        let outcome = remove_member_in_tx(&mut kick, &group_id, member, false)
            .await
            .expect("remove member");
        assert!(matches!(outcome, RemoveMemberOutcome::Removed { .. }));

        let (pool_j, pool_t, group_j, group_t) = (
            pool.clone(),
            pool.clone(),
            group_id.clone(),
            group_id.clone(),
        );
        let mut share_journey = tokio::spawn(async move {
            add_journey_to_group(&pool_j, &group_j, journey_id, member).await
        });
        let mut share_train =
            tokio::spawn(
                async move { add_train_to_group(&pool_t, &group_t, train_id, member).await },
            );
        let wait = std::time::Duration::from_millis(300);
        assert!(
            tokio::time::timeout(wait, &mut share_journey)
                .await
                .is_err(),
            "the journey share must wait for the in-flight removal"
        );
        assert!(
            tokio::time::timeout(wait, &mut share_train).await.is_err(),
            "the train share must wait for the in-flight removal"
        );
        kick.commit().await.expect("commit kick");

        let done = std::time::Duration::from_secs(5);
        let journey_added = tokio::time::timeout(done, share_journey)
            .await
            .expect("journey share completes")
            .expect("task")
            .expect("journey share");
        let train_added = tokio::time::timeout(done, share_train)
            .await
            .expect("train share completes")
            .expect("task")
            .expect("train share");
        assert!(
            !journey_added && !train_added,
            "a removed member's share is refused"
        );
        let shares: i64 = sqlx::query_scalar(
            "SELECT (SELECT COUNT(*) FROM group_journeys WHERE group_id = $1) \
                  + (SELECT COUNT(*) FROM group_trains WHERE group_id = $1)",
        )
        .bind(&group_id)
        .fetch_one(&pool)
        .await
        .expect("count shares");
        assert_eq!(shares, 0);

        sqlx::query("DELETE FROM journeys WHERE user_id = ANY($1)")
            .bind([member, stranger])
            .execute(&pool)
            .await
            .ok();
        sqlx::query("DELETE FROM groups WHERE id = $1")
            .bind(&group_id)
            .execute(&pool)
            .await
            .ok();
        cleanup(&pool, &[owner, member, stranger]).await;
    }

    #[tokio::test]
    #[ignore = "requires a live database; see the plan's Global Constraints for the \
                DATABASE_URL incantation, then run with `cargo test -p api \
                remove_journey_from_group_allows_the_sharer_to_remove_their_own_journey \
                -- --ignored --test-threads=1`"]
    async fn remove_journey_from_group_allows_the_sharer_to_remove_their_own_journey() {
        let pool = connect().await;
        seed_user(&pool, "TEST-GROUPS-REMOVEJOURNEY-1").await;
        let group_id = create_group(
            &pool,
            "Remove Journey Test 1",
            "TEST-GROUPS-REMOVEJOURNEY-1",
        )
        .await
        .expect("create group");
        let journey_id = seed_journey(&pool, "TEST-GROUPS-REMOVEJOURNEY-1").await;
        add_journey_to_group(&pool, &group_id, journey_id, "TEST-GROUPS-REMOVEJOURNEY-1")
            .await
            .expect("add");

        let removed = remove_journey_from_group(
            &pool,
            &group_id,
            journey_id,
            "TEST-GROUPS-REMOVEJOURNEY-1",
            false, // plain member, but they ARE the sharer
        )
        .await
        .expect("remove");
        assert!(removed);

        sqlx::query("DELETE FROM journeys WHERE id = $1")
            .bind(journey_id)
            .execute(&pool)
            .await
            .ok();
        sqlx::query("DELETE FROM groups WHERE id = $1")
            .bind(&group_id)
            .execute(&pool)
            .await
            .ok();
        cleanup(&pool, &["TEST-GROUPS-REMOVEJOURNEY-1"]).await;
    }

    #[tokio::test]
    #[ignore = "requires a live database; see the plan's Global Constraints for the \
                DATABASE_URL incantation, then run with `cargo test -p api \
                remove_journey_from_group_denies_a_plain_member_removing_someone_elses_journey \
                -- --ignored --test-threads=1`"]
    async fn remove_journey_from_group_denies_a_plain_member_removing_someone_elses_journey() {
        let pool = connect().await;
        seed_user(&pool, "TEST-GROUPS-REMOVEJOURNEY-OWNER-2").await;
        seed_user(&pool, "TEST-GROUPS-REMOVEJOURNEY-OTHER-2").await;
        let group_id = create_group(
            &pool,
            "Remove Journey Test 2",
            "TEST-GROUPS-REMOVEJOURNEY-OWNER-2",
        )
        .await
        .expect("create group");
        sqlx::query(
            "INSERT INTO group_members (group_id, user_id, role) VALUES ($1, $2, 'member')",
        )
        .bind(&group_id)
        .bind("TEST-GROUPS-REMOVEJOURNEY-OTHER-2")
        .execute(&pool)
        .await
        .expect("seed member");
        let journey_id = seed_journey(&pool, "TEST-GROUPS-REMOVEJOURNEY-OWNER-2").await;
        add_journey_to_group(
            &pool,
            &group_id,
            journey_id,
            "TEST-GROUPS-REMOVEJOURNEY-OWNER-2",
        )
        .await
        .expect("add");

        let removed = remove_journey_from_group(
            &pool,
            &group_id,
            journey_id,
            "TEST-GROUPS-REMOVEJOURNEY-OTHER-2", // did not share it, not a manager
            false,
        )
        .await
        .expect("attempt remove");
        assert!(!removed);

        sqlx::query("DELETE FROM journeys WHERE id = $1")
            .bind(journey_id)
            .execute(&pool)
            .await
            .ok();
        sqlx::query("DELETE FROM groups WHERE id = $1")
            .bind(&group_id)
            .execute(&pool)
            .await
            .ok();
        cleanup(
            &pool,
            &[
                "TEST-GROUPS-REMOVEJOURNEY-OWNER-2",
                "TEST-GROUPS-REMOVEJOURNEY-OTHER-2",
            ],
        )
        .await;
    }

    #[tokio::test]
    #[ignore = "requires a live database; see the plan's Global Constraints for the \
                DATABASE_URL incantation, then run with `cargo test -p api \
                list_group_journeys_returns_shared_journeys_with_attribution -- --ignored --test-threads=1`"]
    async fn list_group_journeys_returns_shared_journeys_with_attribution() {
        let pool = connect().await;
        seed_user(&pool, "TEST-GROUPS-LISTJOURNEY-1").await;
        let group_id = create_group(&pool, "List Journey Test 1", "TEST-GROUPS-LISTJOURNEY-1")
            .await
            .expect("create group");
        let journey_id = seed_journey(&pool, "TEST-GROUPS-LISTJOURNEY-1").await;
        add_journey_to_group(&pool, &group_id, journey_id, "TEST-GROUPS-LISTJOURNEY-1")
            .await
            .expect("add");

        let journeys = list_group_journeys(&pool, &group_id)
            .await
            .expect("list group journeys");
        assert_eq!(journeys.len(), 1);
        assert_eq!(journeys[0].journey_id, journey_id);
        assert_eq!(journeys[0].leg_count, 1);
        assert_eq!(journeys[0].added_by_user_id, "TEST-GROUPS-LISTJOURNEY-1");

        sqlx::query("DELETE FROM journeys WHERE id = $1")
            .bind(journey_id)
            .execute(&pool)
            .await
            .ok();
        sqlx::query("DELETE FROM groups WHERE id = $1")
            .bind(&group_id)
            .execute(&pool)
            .await
            .ok();
        cleanup(&pool, &["TEST-GROUPS-LISTJOURNEY-1"]).await;
    }

    /// A leg to share in `group_and_shared_journey_lists_show_a_pruned_legs_outcome`:
    /// `trains` is the live train; `outcome` is (delay, cancelled) recorded
    /// on the leg; `copy` says whether the leg kept a snapshot document.
    struct PrunedLegCase {
        name: &'static str,
        trains: Option<i64>,
        outcome: Option<(Option<i32>, bool)>,
        copy: bool,
        untracked: bool,
    }

    /// A pruned train's recorded outcome stands in for its status and delay
    /// on the group and shared journey lists (DS-684, as `GET
    /// /Journeys/mine` does for the owner, DS-638), and each row says where
    /// its train detail comes from. A member sees only status, delay and
    /// where the detail comes from: never the leg's copy.
    #[tokio::test]
    #[expect(clippy::too_many_lines, reason = "one scenario across both lists")]
    #[ignore = "requires a live database; run with `cargo test -p api \
                group_and_shared_journey_lists_show_a_pruned_legs_outcome -- --ignored --test-threads=1`"]
    async fn group_and_shared_journey_lists_show_a_pruned_legs_outcome() {
        let pool = connect().await;
        let owner = "TEST-GROUPS-PRUNEDLEG-OWNER";
        let viewer = "TEST-GROUPS-PRUNEDLEG-VIEWER";
        let uids = ["ZGPL01"];
        let clear = || async {
            sqlx::query("DELETE FROM groups WHERE created_by = $1")
                .bind(owner)
                .execute(&pool)
                .await
                .unwrap();
            sqlx::query("DELETE FROM journeys WHERE user_id = $1")
                .bind(owner)
                .execute(&pool)
                .await
                .unwrap();
            sqlx::query("DELETE FROM train_subscriptions WHERE user_id = $1")
                .bind(owner)
                .execute(&pool)
                .await
                .unwrap();
            cleanup(&pool, &[owner, viewer]).await;
            sqlx::query(
                "DELETE FROM train_current_state WHERE trains_id IN \
                 (SELECT id FROM trains WHERE train_uid = ANY($1))",
            )
            .bind(uids.to_vec())
            .execute(&pool)
            .await
            .unwrap();
            sqlx::query("DELETE FROM trains WHERE train_uid = ANY($1)")
                .bind(uids.to_vec())
                .execute(&pool)
                .await
                .unwrap();
        };
        clear().await;

        seed_user(&pool, owner).await;
        seed_user(&pool, viewer).await;
        let group_id = create_group(&pool, "Pruned Leg Test", owner)
            .await
            .expect("create group");
        sqlx::query(
            "INSERT INTO group_members (group_id, user_id, role) VALUES ($1, $2, 'member')",
        )
        .bind(&group_id)
        .bind(viewer)
        .execute(&pool)
        .await
        .expect("seed member");

        let (held,): (i64,) = sqlx::query_as(
            "INSERT INTO trains (train_uid, service_date) VALUES ('ZGPL01', CURRENT_DATE) \
             RETURNING id",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO train_current_state (trains_id, status, last_reported_location, \
                 delay_minutes, updated_at) VALUES ($1, 'en_route', 'Woking', 0, NOW())",
        )
        .bind(held)
        .execute(&pool)
        .await
        .unwrap();

        // One shared journey with one leg each.
        let cases = [
            PrunedLegCase {
                name: "live",
                trains: Some(held),
                outcome: None,
                copy: false,
                untracked: false,
            },
            PrunedLegCase {
                name: "snapshot",
                trains: None,
                outcome: Some((Some(7), false)),
                copy: true,
                untracked: false,
            },
            PrunedLegCase {
                name: "snapshot_cancelled",
                trains: None,
                outcome: Some((None, true)),
                copy: true,
                untracked: false,
            },
            PrunedLegCase {
                name: "unavailable_with_outcome",
                trains: None,
                outcome: Some((Some(4), false)),
                copy: false,
                untracked: false,
            },
            PrunedLegCase {
                name: "unavailable",
                trains: None,
                outcome: None,
                copy: false,
                untracked: false,
            },
            PrunedLegCase {
                name: "untracked",
                trains: None,
                outcome: None,
                copy: false,
                untracked: true,
            },
        ];
        let mut journey_ids = Vec::new();
        for case in &cases {
            let (journey_id,): (i64,) =
                sqlx::query_as("INSERT INTO journeys (user_id) VALUES ($1) RETURNING id")
                    .bind(owner)
                    .fetch_one(&pool)
                    .await
                    .unwrap();
            if case.untracked {
                sqlx::query(
                    "INSERT INTO journey_legs (journey_id, leg_order, service_date, match_mode, \
                         window_searched, kind, transit_mode, origin_place, destination_place, \
                         planned_departure, planned_arrival) \
                     VALUES ($1, 1, CURRENT_DATE, 'manual', FALSE, 'untracked', 'bus', 'Zed', \
                             'Yon', NOW() + INTERVAL '1 day', NOW() + INTERVAL '1 day 1 hour')",
                )
                .bind(journey_id)
                .execute(&pool)
                .await
                .unwrap();
            } else {
                let (subscription,): (i64,) = sqlx::query_as(
                    "INSERT INTO train_subscriptions \
                        (user_id, service_date, resolution_status, trains_id) \
                     VALUES ($1, CURRENT_DATE, 'resolved', $2) RETURNING id",
                )
                .bind(owner)
                .bind(case.trains)
                .fetch_one(&pool)
                .await
                .unwrap();
                let (leg,): (i64,) = sqlx::query_as(
                    "INSERT INTO journey_legs (journey_id, leg_order, service_date, origin_crs, \
                         destination_crs, match_mode, train_subscription_id) \
                     VALUES ($1, 1, CURRENT_DATE, 'WOK', 'WAT', 'auto', $2) RETURNING id",
                )
                .bind(journey_id)
                .bind(subscription)
                .fetch_one(&pool)
                .await
                .unwrap();
                if let Some((delay, cancelled)) = case.outcome {
                    sqlx::query(
                        "UPDATE journey_legs SET final_arrival_delay_minutes = $2, \
                             final_train_cancelled = $3, final_recorded_at = now() \
                         WHERE id = $1",
                    )
                    .bind(leg)
                    .bind(delay)
                    .bind(cancelled)
                    .execute(&pool)
                    .await
                    .unwrap();
                }
                if case.copy {
                    sqlx::query(
                        "UPDATE journey_legs SET final_train_uid = 'ZGPL01', \
                             final_snapshot = '{\"platform\": \"PRIVATE-MARKER-9\"}'::jsonb, \
                             final_snapshot_at = now() WHERE id = $1",
                    )
                    .bind(leg)
                    .execute(&pool)
                    .await
                    .unwrap();
                }
            }
            add_journey_to_group(&pool, &group_id, journey_id, owner)
                .await
                .expect("share the journey");
            journey_ids.push(journey_id);
        }

        let group_journeys = list_group_journeys(&pool, &group_id)
            .await
            .expect("list group journeys");
        let shared_journeys = list_shared_journeys_for_user(&pool, viewer)
            .await
            .expect("list shared journeys");
        let group_json = serde_json::to_value(&group_journeys).unwrap();
        let shared_json = serde_json::to_value(&shared_journeys).unwrap();
        for (list, rows) in [("group", group_json), ("shared", shared_json)] {
            assert!(
                !rows.to_string().contains("PRIVATE-MARKER"),
                "{list}: a member never sees the leg's copy"
            );
            let rows = rows.as_array().unwrap();
            assert_eq!(rows.len(), cases.len(), "{list}");
            let row = |name: &str| {
                let at = cases.iter().position(|case| case.name == name).unwrap();
                rows.iter()
                    .find(|row| row["journeyId"] == journey_ids[at])
                    .unwrap_or_else(|| panic!("{list}: {name} missing"))
            };

            let live = row("live");
            assert_eq!(live["trainDetail"], "live", "{list}");
            assert!(live["snapshotAt"].is_null(), "{list}");
            assert_eq!(live["status"], "en_route", "{list}");

            let late = row("snapshot");
            assert_eq!(late["trainDetail"], "snapshot", "{list}");
            assert!(late["snapshotAt"].is_string(), "{list}: {late}");
            assert_eq!(late["status"], "completed", "{list}");
            assert_eq!(late["delayMinutes"], 7, "{list}");
            assert_eq!(late["delayBasis"], "public", "{list}");
            assert_eq!(late["delayProvisional"], false, "{list}");

            let cancelled = row("snapshot_cancelled");
            assert_eq!(cancelled["trainDetail"], "snapshot", "{list}");
            assert_eq!(cancelled["status"], "cancelled", "{list}");
            assert!(cancelled["delayMinutes"].is_null(), "{list}");

            let outcome_only = row("unavailable_with_outcome");
            assert_eq!(outcome_only["trainDetail"], "unavailable", "{list}");
            assert!(outcome_only["snapshotAt"].is_null(), "{list}");
            assert_eq!(outcome_only["status"], "completed", "{list}");
            assert_eq!(outcome_only["delayMinutes"], 4, "{list}");

            let nothing = row("unavailable");
            assert_eq!(nothing["trainDetail"], "unavailable", "{list}");
            assert!(nothing["status"].is_null(), "{list}");
            assert!(nothing["delayMinutes"].is_null(), "{list}");

            let untracked = row("untracked");
            assert!(untracked["trainDetail"].is_null(), "{list}");
            assert!(untracked["snapshotAt"].is_null(), "{list}");
            assert!(untracked["status"].is_null(), "{list}");
        }

        clear().await;
    }

    #[tokio::test]
    #[ignore = "requires a live database; see the plan's Global Constraints for the \
                DATABASE_URL incantation, then run with `cargo test -p api \
                list_group_journeys_survives_deletion_of_the_journeys_first_leg -- --ignored --test-threads=1`"]
    async fn list_group_journeys_survives_deletion_of_the_journeys_first_leg() {
        // 2026-09 review finding (Medium): `journeys::delete_leg` never
        // renumbers `leg_order` for the legs left behind, so a journey
        // whose ORIGINAL leg_order=1 leg gets deleted has no row with
        // `leg_order = 1` at all afterwards. This pins down that such a
        // journey still shows up here (via `MIN(leg_order)`), not
        // silently dropped by the old `jl.leg_order = 1` inner join.
        let pool = connect().await;
        seed_user(&pool, "TEST-GROUPS-LISTJOURNEY-GAP-1").await;
        let group_id = create_group(
            &pool,
            "List Journey Gap Test",
            "TEST-GROUPS-LISTJOURNEY-GAP-1",
        )
        .await
        .expect("create group");
        let journey_id = seed_journey(&pool, "TEST-GROUPS-LISTJOURNEY-GAP-1").await;
        sqlx::query(
            "INSERT INTO journey_legs \
                (journey_id, leg_order, origin_crs, destination_crs, service_date, match_mode) \
             VALUES ($1, 2, 'WAT', 'PAD', CURRENT_DATE, 'manual')",
        )
        .bind(journey_id)
        .execute(&pool)
        .await
        .expect("seed second leg");
        let (first_leg_id,): (i64,) =
            sqlx::query_as("SELECT id FROM journey_legs WHERE journey_id = $1 AND leg_order = 1")
                .bind(journey_id)
                .fetch_one(&pool)
                .await
                .expect("read first leg id");

        add_journey_to_group(
            &pool,
            &group_id,
            journey_id,
            "TEST-GROUPS-LISTJOURNEY-GAP-1",
        )
        .await
        .expect("add");

        // Delete the journey's ORIGINAL leg 1 via the real production
        // function, not a raw SQL `DELETE`, so this exercises the exact
        // code path the finding names.
        let journey_also_deleted = crate::data::journeys::delete_leg(
            &pool,
            journey_id,
            first_leg_id,
            "TEST-GROUPS-LISTJOURNEY-GAP-1",
        )
        .await
        .expect("delete leg 1")
        .expect("leg existed");
        assert!(
            !journey_also_deleted,
            "the journey has a second leg, it must survive the delete"
        );

        let journeys = list_group_journeys(&pool, &group_id)
            .await
            .expect("list group journeys");
        assert_eq!(
            journeys.len(),
            1,
            "the journey must still be listed after its leg_order=1 leg was deleted"
        );
        assert_eq!(journeys[0].journey_id, journey_id);
        assert_eq!(journeys[0].leg_count, 1);

        sqlx::query("DELETE FROM journeys WHERE id = $1")
            .bind(journey_id)
            .execute(&pool)
            .await
            .ok();
        sqlx::query("DELETE FROM groups WHERE id = $1")
            .bind(&group_id)
            .execute(&pool)
            .await
            .ok();
        cleanup(&pool, &["TEST-GROUPS-LISTJOURNEY-GAP-1"]).await;
    }

    #[tokio::test]
    #[ignore = "requires a live database; run with `DATABASE_URL=... cargo test -p api \
                group_journey_lists_name_the_whole_journey_from_its_legs \
                -- --ignored --test-threads=1`"]
    async fn group_journey_lists_name_the_whole_journey_from_its_legs() {
        // An unmatched journey has no train pin, so the pin fields are
        // empty; the whole-journey fields still name it from the first
        // leg's origin to the LAST leg's destination.
        let pool = connect().await;
        let owner = "TEST-GROUPS-JOURNEY-NAME-OWNER";
        let viewer = "TEST-GROUPS-JOURNEY-NAME-VIEWER";
        seed_user(&pool, owner).await;
        seed_user(&pool, viewer).await;
        let group_id = create_group(&pool, "Journey Name Test", owner)
            .await
            .expect("create group");
        sqlx::query(
            "INSERT INTO group_members (group_id, user_id, role) VALUES ($1, $2, 'member')",
        )
        .bind(&group_id)
        .bind(viewer)
        .execute(&pool)
        .await
        .expect("seed member");
        let journey_id = seed_journey(&pool, owner).await;
        sqlx::query(
            "INSERT INTO journey_legs \
                (journey_id, leg_order, origin_crs, destination_crs, service_date, match_mode) \
             VALUES ($1, 2, 'WAT', 'PAD', CURRENT_DATE, 'manual'), \
                    ($1, 4, 'PAD', 'BRI', CURRENT_DATE, 'manual')",
        )
        .bind(journey_id)
        .execute(&pool)
        .await
        .expect("seed later legs");
        add_journey_to_group(&pool, &group_id, journey_id, owner)
            .await
            .expect("add");

        let in_group = list_group_journeys(&pool, &group_id)
            .await
            .expect("list group journeys");
        let shared = list_shared_journeys_for_user(&pool, viewer)
            .await
            .expect("list shared journeys");
        for (first_origin, last_destination, leg_count, pin_origin) in [
            (
                in_group[0].first_origin_crs.as_deref(),
                in_group[0].last_destination_crs.as_deref(),
                in_group[0].leg_count,
                in_group[0].pin_origin_crs.as_deref(),
            ),
            (
                shared[0].first_origin_crs.as_deref(),
                shared[0].last_destination_crs.as_deref(),
                shared[0].leg_count,
                shared[0].pin_origin_crs.as_deref(),
            ),
        ] {
            assert_eq!(first_origin, Some("WOK"));
            assert_eq!(last_destination, Some("BRI"));
            assert_eq!(leg_count, 3);
            assert_eq!(pin_origin, None, "no train bound, so no pin");
        }
        let json = serde_json::to_value(&in_group[0]).expect("serialize");
        assert_eq!(json["lastDestinationCrs"], "BRI");
        assert_eq!(json["firstOriginCrs"], "WOK");

        sqlx::query("DELETE FROM journeys WHERE id = $1")
            .bind(journey_id)
            .execute(&pool)
            .await
            .ok();
        sqlx::query("DELETE FROM groups WHERE id = $1")
            .bind(&group_id)
            .execute(&pool)
            .await
            .ok();
        cleanup(&pool, &[owner, viewer]).await;
    }

    /// Timetable and live fixtures (`trains`, `train_current_state`, the
    /// schedule products) go in as the schema owner when the role split is
    /// on, as the other suites seed schedule products; the api role is not
    /// what writes them in production.
    async fn fixture_pool(pool: &PgPool) -> PgPool {
        match std::env::var("MIGRATION_DATABASE_URL") {
            Ok(url) if !url.is_empty() => PgPoolOptions::new()
                .max_connections(1)
                .connect(&url)
                .await
                .expect("connect to MIGRATION_DATABASE_URL for fixtures"),
            _ => pool.clone(),
        }
    }

    /// 2026-10-20: every group and shared list carries the owner's
    /// `trackingPhase` and `serviceMode`, and a journey row says what its
    /// summarised leg is, so a planned train, one not in the timetable, a
    /// bus, a live train and a walk-and-Tube journey read the same as on
    /// the owner's own pages.
    #[tokio::test]
    #[ignore = "requires a live database; run with `DATABASE_URL=... cargo test -p api \
                group_and_shared_rows_carry_the_tracking_phase -- --ignored --test-threads=1`"]
    #[expect(
        clippy::too_many_lines,
        reason = "one fixture set read back through all four lists"
    )]
    async fn group_and_shared_rows_carry_the_tracking_phase() {
        use crate::data::journeys::UntrackedStatus;
        use crate::data::schedule_services::ServiceMode;
        use crate::data::tracking_phase::TrackingPhase;

        let pool = connect().await;
        let fixtures = fixture_pool(&pool).await;
        let owner = "TEST-GROUPS-PHASE-OWNER";
        let viewer = "TEST-GROUPS-PHASE-VIEWER";
        // Planned, not in the timetable, a bus, live.
        let uids = ["ZGPH01", "ZGPH02", "ZGPH03", "ZGPH04"];
        let date = crate::routes::london_today() + chrono::Duration::days(3);
        let clear = || async {
            for user in [owner, viewer] {
                sqlx::query("DELETE FROM journeys WHERE user_id = $1")
                    .bind(user)
                    .execute(&pool)
                    .await
                    .unwrap();
                sqlx::query("DELETE FROM train_subscriptions WHERE user_id = $1")
                    .bind(user)
                    .execute(&pool)
                    .await
                    .unwrap();
                sqlx::query("DELETE FROM groups WHERE created_by = $1")
                    .bind(user)
                    .execute(&pool)
                    .await
                    .unwrap();
            }
            cleanup(&pool, &[owner, viewer]).await;
            sqlx::query("DELETE FROM schedule_destination_departures WHERE train_uid = ANY($1)")
                .bind(uids.to_vec())
                .execute(&fixtures)
                .await
                .unwrap();
            sqlx::query("DELETE FROM schedule_services WHERE uid = ANY($1)")
                .bind(uids.to_vec())
                .execute(&fixtures)
                .await
                .unwrap();
            sqlx::query(
                "DELETE FROM train_current_state WHERE trains_id IN \
                 (SELECT id FROM trains WHERE train_uid = ANY($1))",
            )
            .bind(uids.to_vec())
            .execute(&fixtures)
            .await
            .unwrap();
            sqlx::query("DELETE FROM trains WHERE train_uid = ANY($1)")
                .bind(uids.to_vec())
                .execute(&fixtures)
                .await
                .unwrap();
        };
        clear().await;

        // ZGPH01 leaves its origin at 07:10 London time three days out: its
        // Activation is not due. ZGPH03 is a bus. ZGPH04 is running.
        sqlx::query(
            "INSERT INTO schedule_destination_departures \
                (service_date, destination_crs, scheduled, train_uid, origin_crs, true_origin_crs) \
             VALUES ($1, 'WAT', '07:10', 'ZGPH01', 'WOK', 'WOK'), \
                    ($1, 'WAT', '09:00', 'ZGPH03', 'GLD', 'GLD')",
        )
        .bind(date)
        .execute(&fixtures)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO schedule_services (service_date, uid, mode, stp) \
             VALUES ($1, 'ZGPH03', 'bus', 'P')",
        )
        .bind(date)
        .execute(&fixtures)
        .await
        .unwrap();
        let mut trains_ids = Vec::new();
        for uid in uids {
            let (id,): (i64,) = sqlx::query_as(
                "INSERT INTO trains (train_uid, service_date) VALUES ($1, $2) RETURNING id",
            )
            .bind(uid)
            .bind(date)
            .fetch_one(&fixtures)
            .await
            .unwrap();
            trains_ids.push(id);
        }
        sqlx::query(
            "INSERT INTO train_current_state (trains_id, status, last_reported_location, \
                 delay_minutes, updated_at) VALUES ($1, 'en_route', 'Woking', 0, NOW())",
        )
        .bind(trains_ids[3])
        .execute(&fixtures)
        .await
        .unwrap();

        seed_user(&pool, owner).await;
        seed_user(&pool, viewer).await;
        let group_id = create_group(&pool, "Phase Test", owner)
            .await
            .expect("create group");
        sqlx::query(
            "INSERT INTO group_members (group_id, user_id, role) VALUES ($1, $2, 'member')",
        )
        .bind(&group_id)
        .bind(viewer)
        .execute(&pool)
        .await
        .expect("seed member");

        let mut journey_ids = Vec::new();
        for (trains_id, resolution) in trains_ids.iter().zip([
            "schedule_matched",
            "schedule_matched",
            "schedule_matched",
            "resolved",
        ]) {
            let (subscription,): (i64,) = sqlx::query_as(
                "INSERT INTO train_subscriptions \
                    (user_id, service_date, pin_origin_crs, pin_destination_crs, \
                     pin_scheduled_departure, trains_id, resolution_status) \
                 VALUES ($1, $2, 'WOK', 'WAT', NOW(), $3, $4) RETURNING id",
            )
            .bind(owner)
            .bind(date)
            .bind(trains_id)
            .bind(resolution)
            .fetch_one(&pool)
            .await
            .unwrap();
            add_train_to_group(&pool, &group_id, subscription, owner)
                .await
                .expect("share the train");
            let (journey_id,): (i64,) =
                sqlx::query_as("INSERT INTO journeys (user_id) VALUES ($1) RETURNING id")
                    .bind(owner)
                    .fetch_one(&pool)
                    .await
                    .unwrap();
            // A walk before the train: the row still summarises the train.
            sqlx::query(
                "INSERT INTO journey_legs \
                    (journey_id, leg_order, service_date, match_mode, kind, transit_mode, \
                     planned_departure, planned_arrival) \
                 VALUES ($1, 1, $2, 'manual', 'untracked', 'walk', NOW(), NOW())",
            )
            .bind(journey_id)
            .bind(date)
            .execute(&pool)
            .await
            .unwrap();
            sqlx::query(
                "INSERT INTO journey_legs \
                    (journey_id, leg_order, origin_crs, destination_crs, service_date, \
                     match_mode, train_subscription_id) \
                 VALUES ($1, 2, 'WOK', 'WAT', $2, 'manual', $3)",
            )
            .bind(journey_id)
            .bind(date)
            .bind(subscription)
            .execute(&pool)
            .await
            .unwrap();
            journey_ids.push(journey_id);
        }
        // Walk then Tube, no train at all; and a journey still searching
        // for its train.
        let (untracked_journey,): (i64,) =
            sqlx::query_as("INSERT INTO journeys (user_id) VALUES ($1) RETURNING id")
                .bind(owner)
                .fetch_one(&pool)
                .await
                .unwrap();
        sqlx::query(
            "INSERT INTO journey_legs \
                (journey_id, leg_order, service_date, match_mode, kind, transit_mode, \
                 planned_departure, planned_arrival) \
             VALUES ($1, 1, $2, 'manual', 'untracked', 'walk', \
                     NOW() + INTERVAL '2 hours', NOW() + INTERVAL '130 minutes'), \
                    ($1, 2, $2, 'manual', 'untracked', 'tube', \
                     NOW() + INTERVAL '130 minutes', NOW() + INTERVAL '150 minutes')",
        )
        .bind(untracked_journey)
        .bind(date)
        .execute(&pool)
        .await
        .unwrap();
        let open_journey = seed_journey(&pool, owner).await;
        for journey_id in journey_ids
            .iter()
            .chain([&untracked_journey, &open_journey])
        {
            add_journey_to_group(&pool, &group_id, *journey_id, owner)
                .await
                .expect("share the journey");
        }

        let expected = [
            (TrackingPhase::Planned, ServiceMode::Train),
            (TrackingPhase::NoTimetable, ServiceMode::Train),
            (TrackingPhase::TimetableOnly, ServiceMode::Bus),
            (TrackingPhase::Live, ServiceMode::Train),
        ];
        let group_trains = list_group_trains(&pool, &group_id).await.expect("list");
        let shared_trains = list_shared_trains_for_user(&pool, viewer)
            .await
            .expect("list shared");
        for (list, rows) in [
            (
                "group",
                group_trains
                    .iter()
                    .map(|t| {
                        (
                            t.train_uid.clone(),
                            t.tracking_phase,
                            t.service.0,
                            t.first_report_expected_at,
                        )
                    })
                    .collect::<Vec<_>>(),
            ),
            (
                "shared",
                shared_trains
                    .iter()
                    .map(|t| {
                        (
                            t.train_uid.clone(),
                            t.tracking_phase,
                            t.service.0,
                            t.first_report_expected_at,
                        )
                    })
                    .collect(),
            ),
        ] {
            assert_eq!(rows.len(), 4, "{list}: {rows:?}");
            for (uid, (phase, mode)) in uids.iter().zip(expected) {
                let row = rows
                    .iter()
                    .find(|row| row.0.as_deref() == Some(*uid))
                    .unwrap_or_else(|| panic!("{list}: {uid} missing"));
                assert_eq!((row.1, row.2), (Some(phase), mode), "{list}: {uid}");
                assert_eq!(
                    row.3.is_some(),
                    phase == TrackingPhase::Planned,
                    "{list}: {uid} first report time"
                );
            }
        }

        let group_journeys = list_group_journeys(&pool, &group_id)
            .await
            .expect("list journeys");
        let shared_journeys = list_shared_journeys_for_user(&pool, viewer)
            .await
            .expect("list shared journeys");
        let group_json = serde_json::to_value(&group_journeys).unwrap();
        let shared_json = serde_json::to_value(&shared_journeys).unwrap();
        for (list, rows) in [("group", group_json), ("shared", shared_json)] {
            let rows = rows.as_array().unwrap();
            assert_eq!(rows.len(), 6, "{list}");
            let row = |journey_id: i64| {
                rows.iter()
                    .find(|row| row["journeyId"] == journey_id)
                    .unwrap_or_else(|| panic!("{list}: journey {journey_id} missing"))
            };
            for ((journey_id, uid), (phase, mode)) in journey_ids.iter().zip(uids).zip(expected) {
                let row = row(*journey_id);
                assert_eq!(row["kind"], "train", "{list}: {uid}");
                assert_eq!(row["trainUid"], uid, "{list}: the train, not the walk");
                assert_eq!(
                    row["trackingPhase"],
                    serde_json::to_value(phase).unwrap(),
                    "{list}: {uid}"
                );
                assert_eq!(
                    row["serviceMode"],
                    serde_json::to_value(mode).unwrap(),
                    "{list}: {uid}"
                );
                assert_eq!(row["liveTracking"], mode == ServiceMode::Train);
                assert!(row["untrackedStatus"].is_null());
                assert!(row["transitMode"].is_null());
            }
            let untracked = row(untracked_journey);
            assert_eq!(untracked["kind"], "untracked", "{list}");
            assert_eq!(untracked["transitMode"], "walk", "{list}: the first leg");
            assert_eq!(
                untracked["untrackedStatus"],
                serde_json::to_value(UntrackedStatus::Planned).unwrap()
            );
            assert!(untracked["plannedDeparture"].is_string());
            assert!(untracked["plannedArrival"].is_string());
            assert!(untracked["resolutionStatus"].is_null());
            assert!(untracked["trackingPhase"].is_null());
            assert!(
                untracked.get("serviceMode").is_none(),
                "{list}: no train, no mode"
            );
            let open = row(open_journey);
            assert_eq!(open["kind"], "train", "{list}");
            assert!(open["resolutionStatus"].is_null());
            assert!(open["trackingPhase"].is_null());
            assert!(open["untrackedStatus"].is_null());
            assert!(open.get("serviceMode").is_none());
            for row in rows {
                let keys = row.as_object().unwrap();
                for never in ["trackedAt", "addedAt", "notificationsEnabled", "tickets"] {
                    assert!(!keys.contains_key(never), "{list}: {never}");
                }
            }
        }

        clear().await;
    }

    #[tokio::test]
    #[ignore = "requires a live database; run with `DATABASE_URL=... cargo test -p api \
                list_shared_journeys_for_user_survives_deletion_of_the_journeys_first_leg \
                -- --ignored --test-threads=1`"]
    async fn list_shared_journeys_for_user_survives_deletion_of_the_journeys_first_leg() {
        // Same finding as `list_group_journeys_survives_deletion_of_the_
        // journeys_first_leg` immediately above, exercised against this
        // query's own copy of the `jl.leg_order = 1` join instead --
        // both were fixed, so both need their own regression coverage.
        let pool = connect().await;
        seed_user(&pool, "TEST-GROUPS-LISTJOURNEY-GAP-OWNER").await;
        seed_user(&pool, "TEST-GROUPS-LISTJOURNEY-GAP-VIEWER").await;
        let group_id = create_group(
            &pool,
            "Shared Journey Gap Test",
            "TEST-GROUPS-LISTJOURNEY-GAP-OWNER",
        )
        .await
        .expect("create group");
        sqlx::query(
            "INSERT INTO group_members (group_id, user_id, role) VALUES ($1, $2, 'member')",
        )
        .bind(&group_id)
        .bind("TEST-GROUPS-LISTJOURNEY-GAP-VIEWER")
        .execute(&pool)
        .await
        .expect("seed member");
        let journey_id = seed_journey(&pool, "TEST-GROUPS-LISTJOURNEY-GAP-OWNER").await;
        sqlx::query(
            "INSERT INTO journey_legs \
                (journey_id, leg_order, origin_crs, destination_crs, service_date, match_mode) \
             VALUES ($1, 2, 'WAT', 'PAD', CURRENT_DATE, 'manual')",
        )
        .bind(journey_id)
        .execute(&pool)
        .await
        .expect("seed second leg");
        let (first_leg_id,): (i64,) =
            sqlx::query_as("SELECT id FROM journey_legs WHERE journey_id = $1 AND leg_order = 1")
                .bind(journey_id)
                .fetch_one(&pool)
                .await
                .expect("read first leg id");

        add_journey_to_group(
            &pool,
            &group_id,
            journey_id,
            "TEST-GROUPS-LISTJOURNEY-GAP-OWNER",
        )
        .await
        .expect("add");

        crate::data::journeys::delete_leg(
            &pool,
            journey_id,
            first_leg_id,
            "TEST-GROUPS-LISTJOURNEY-GAP-OWNER",
        )
        .await
        .expect("delete leg 1")
        .expect("leg existed");

        let journeys = list_shared_journeys_for_user(&pool, "TEST-GROUPS-LISTJOURNEY-GAP-VIEWER")
            .await
            .expect("list shared journeys");
        assert_eq!(
            journeys.len(),
            1,
            "the journey must still be listed after its leg_order=1 leg was deleted"
        );
        assert_eq!(journeys[0].journey_id, journey_id);

        sqlx::query("DELETE FROM journeys WHERE id = $1")
            .bind(journey_id)
            .execute(&pool)
            .await
            .ok();
        sqlx::query("DELETE FROM groups WHERE id = $1")
            .bind(&group_id)
            .execute(&pool)
            .await
            .ok();
        cleanup(
            &pool,
            &[
                "TEST-GROUPS-LISTJOURNEY-GAP-OWNER",
                "TEST-GROUPS-LISTJOURNEY-GAP-VIEWER",
            ],
        )
        .await;
    }

    #[tokio::test]
    #[ignore = "requires a live database; see the plan's Global Constraints for the \
                DATABASE_URL incantation, then run with `cargo test -p api \
                remove_member_deletes_a_departed_members_shared_journeys_in_the_same_transaction \
                -- --ignored --test-threads=1`"]
    async fn remove_member_deletes_a_departed_members_shared_journeys_in_the_same_transaction() {
        let pool = connect().await;
        seed_user(&pool, "TEST-GROUPS-REMOVE-OWNER-J1").await;
        seed_user(&pool, "TEST-GROUPS-REMOVE-MEMBER-J1").await;
        let group_id = create_group(
            &pool,
            "Remove Journey Cleanup Test",
            "TEST-GROUPS-REMOVE-OWNER-J1",
        )
        .await
        .expect("create group");
        sqlx::query(
            "INSERT INTO group_members (group_id, user_id, role) VALUES ($1, $2, 'member')",
        )
        .bind(&group_id)
        .bind("TEST-GROUPS-REMOVE-MEMBER-J1")
        .execute(&pool)
        .await
        .expect("seed member");
        let journey_id = seed_journey(&pool, "TEST-GROUPS-REMOVE-MEMBER-J1").await;
        add_journey_to_group(&pool, &group_id, journey_id, "TEST-GROUPS-REMOVE-MEMBER-J1")
            .await
            .expect("share the journey into the group");

        let outcome = remove_member(&pool, &group_id, "TEST-GROUPS-REMOVE-MEMBER-J1", true)
            .await
            .expect("remove member");
        assert_eq!(outcome, RemoveMemberOutcome::Removed { new_owner: None });

        let remaining_shared: (i64,) =
            sqlx::query_as("SELECT COUNT(*) FROM group_journeys WHERE group_id = $1")
                .bind(&group_id)
                .fetch_one(&pool)
                .await
                .expect("count group_journeys");
        assert_eq!(
            remaining_shared.0, 0,
            "the departed member's shared journey should be pulled"
        );

        sqlx::query("DELETE FROM journeys WHERE id = $1")
            .bind(journey_id)
            .execute(&pool)
            .await
            .ok();
        sqlx::query("DELETE FROM groups WHERE id = $1")
            .bind(&group_id)
            .execute(&pool)
            .await
            .ok();
        cleanup(
            &pool,
            &[
                "TEST-GROUPS-REMOVE-OWNER-J1",
                "TEST-GROUPS-REMOVE-MEMBER-J1",
            ],
        )
        .await;
    }

    #[tokio::test]
    #[ignore = "requires a live database; see the plan's Global Constraints for the \
                DATABASE_URL incantation, then run with `cargo test -p api \
                list_shared_trains_for_user_returns_other_members_trains_tagged_with_their_group \
                -- --ignored --test-threads=1`"]
    async fn list_shared_trains_for_user_returns_other_members_trains_tagged_with_their_group() {
        let pool = connect().await;
        seed_user(&pool, "TEST-GROUPS-SHAREDMINE-SHARER").await;
        seed_user(&pool, "TEST-GROUPS-SHAREDMINE-VIEWER").await;
        let group_id = create_group(&pool, "Shared Mine Test", "TEST-GROUPS-SHAREDMINE-SHARER")
            .await
            .expect("create group");
        sqlx::query(
            "INSERT INTO group_members (group_id, user_id, role) VALUES ($1, $2, 'member')",
        )
        .bind(&group_id)
        .bind("TEST-GROUPS-SHAREDMINE-VIEWER")
        .execute(&pool)
        .await
        .expect("seed member");
        let train_id = seed_train_subscription(&pool, "TEST-GROUPS-SHAREDMINE-SHARER").await;
        add_train_to_group(&pool, &group_id, train_id, "TEST-GROUPS-SHAREDMINE-SHARER")
            .await
            .expect("add");

        let shared = list_shared_trains_for_user(&pool, "TEST-GROUPS-SHAREDMINE-VIEWER")
            .await
            .expect("list shared trains");
        assert_eq!(shared.len(), 1);
        assert_eq!(shared[0].train_subscription_id, train_id);
        assert_eq!(shared[0].group_id, group_id);
        assert_eq!(shared[0].group_name, "Shared Mine Test");
        assert_eq!(shared[0].added_by_user_id, "TEST-GROUPS-SHAREDMINE-SHARER");
        assert_eq!(
            shared[0].added_by_name.as_deref(),
            Some("TEST-GROUPS-SHAREDMINE-SHARER"),
            "the sharer's display name is what the tag on the row renders"
        );
        assert_eq!(shared[0].pin_origin_crs.as_deref(), Some("WOK"));

        // The sharer's OWN list never repeats their own train back at them
        // -- it's already in their `list_tracked_trains_for_user` half of
        // the same page.
        let sharers_own = list_shared_trains_for_user(&pool, "TEST-GROUPS-SHAREDMINE-SHARER")
            .await
            .expect("list the sharer's shared trains");
        assert!(
            sharers_own.is_empty(),
            "a caller's own tracked train must never come back as a shared one, got {sharers_own:?}"
        );

        sqlx::query("DELETE FROM train_subscriptions WHERE id = $1")
            .bind(train_id)
            .execute(&pool)
            .await
            .ok();
        sqlx::query("DELETE FROM groups WHERE id = $1")
            .bind(&group_id)
            .execute(&pool)
            .await
            .ok();
        cleanup(
            &pool,
            &[
                "TEST-GROUPS-SHAREDMINE-SHARER",
                "TEST-GROUPS-SHAREDMINE-VIEWER",
            ],
        )
        .await;
    }

    /// DS-111: a train tracked by UID has no stored pin, so the shared and
    /// group lists named it "Unknown station" even once its shared `trains`
    /// row knew the route. Both lists now fall back to that row's route.
    #[tokio::test]
    #[ignore = "requires a live database; see the plan's Global Constraints for the \
                DATABASE_URL incantation, then run with `cargo test -p api \
                shared_and_group_train_lists_fall_back_to_the_trains_route \
                -- --ignored --test-threads=1`"]
    async fn shared_and_group_train_lists_fall_back_to_the_trains_route() {
        let pool = connect().await;
        let sharer = "TEST-GROUPS-NULLPIN-SHARER";
        let viewer = "TEST-GROUPS-NULLPIN-VIEWER";
        seed_user(&pool, sharer).await;
        seed_user(&pool, viewer).await;
        let group_id = create_group(&pool, "Null Pin Test", sharer)
            .await
            .expect("create group");
        sqlx::query(
            "INSERT INTO group_members (group_id, user_id, role) VALUES ($1, $2, 'member')",
        )
        .bind(&group_id)
        .bind(viewer)
        .execute(&pool)
        .await
        .expect("seed member");
        let trains_id = crate::data::trains::find_or_create_train(
            &pool,
            "TEST-GROUPS-NULLPIN-UID",
            "2026-09-06".parse().unwrap(),
        )
        .await
        .expect("seed a bare trains row");
        let subscription_id =
            crate::data::train_tracking::create_subscription_for_train(&pool, trains_id, sharer)
                .await
                .expect("track by UID");
        sqlx::query("UPDATE trains SET origin_crs = 'WOK', destination_crs = 'WAT' WHERE id = $1")
            .bind(trains_id)
            .execute(&pool)
            .await
            .expect("timetable arrives later");
        add_train_to_group(&pool, &group_id, subscription_id, sharer)
            .await
            .expect("share");

        let shared_with_viewer = list_shared_trains_for_user(&pool, viewer)
            .await
            .expect("list shared trains");
        assert_eq!(shared_with_viewer.len(), 1);
        assert_eq!(shared_with_viewer[0].pin_origin_crs.as_deref(), Some("WOK"));
        assert_eq!(
            shared_with_viewer[0].pin_destination_crs.as_deref(),
            Some("WAT")
        );
        let in_group = list_group_trains(&pool, &group_id)
            .await
            .expect("list group trains");
        assert_eq!(in_group.len(), 1);
        assert_eq!(in_group[0].pin_origin_crs.as_deref(), Some("WOK"));
        assert_eq!(in_group[0].pin_destination_crs.as_deref(), Some("WAT"));

        sqlx::query("DELETE FROM train_subscriptions WHERE id = $1")
            .bind(subscription_id)
            .execute(&pool)
            .await
            .ok();
        sqlx::query("DELETE FROM trains WHERE id = $1")
            .bind(trains_id)
            .execute(&pool)
            .await
            .ok();
        sqlx::query("DELETE FROM groups WHERE id = $1")
            .bind(&group_id)
            .execute(&pool)
            .await
            .ok();
        cleanup(&pool, &[sharer, viewer]).await;
    }

    #[tokio::test]
    #[ignore = "requires a live database; see the plan's Global Constraints for the \
                DATABASE_URL incantation, then run with `cargo test -p api \
                list_shared_trains_for_user_never_leaks_a_group_the_caller_is_not_in \
                -- --ignored --test-threads=1`"]
    async fn list_shared_trains_for_user_never_leaks_a_group_the_caller_is_not_in() {
        let pool = connect().await;
        seed_user(&pool, "TEST-GROUPS-SHAREDLEAK-SHARER").await;
        seed_user(&pool, "TEST-GROUPS-SHAREDLEAK-STRANGER").await;
        let group_id = create_group(&pool, "Shared Leak Test", "TEST-GROUPS-SHAREDLEAK-SHARER")
            .await
            .expect("create group");
        let train_id = seed_train_subscription(&pool, "TEST-GROUPS-SHAREDLEAK-SHARER").await;
        add_train_to_group(&pool, &group_id, train_id, "TEST-GROUPS-SHAREDLEAK-SHARER")
            .await
            .expect("add");

        let stranger = list_shared_trains_for_user(&pool, "TEST-GROUPS-SHAREDLEAK-STRANGER")
            .await
            .expect("list shared trains");
        assert!(
            stranger.is_empty(),
            "a non-member must see nothing from this group, got {stranger:?}"
        );

        sqlx::query("DELETE FROM train_subscriptions WHERE id = $1")
            .bind(train_id)
            .execute(&pool)
            .await
            .ok();
        sqlx::query("DELETE FROM groups WHERE id = $1")
            .bind(&group_id)
            .execute(&pool)
            .await
            .ok();
        cleanup(
            &pool,
            &[
                "TEST-GROUPS-SHAREDLEAK-SHARER",
                "TEST-GROUPS-SHAREDLEAK-STRANGER",
            ],
        )
        .await;
    }

    #[tokio::test]
    #[ignore = "requires a live database; see the plan's Global Constraints for the \
                DATABASE_URL incantation, then run with `cargo test -p api \
                list_shared_trains_for_user_returns_one_row_per_group_a_train_is_shared_into \
                -- --ignored --test-threads=1`"]
    async fn list_shared_trains_for_user_returns_one_row_per_group_a_train_is_shared_into() {
        let pool = connect().await;
        seed_user(&pool, "TEST-GROUPS-SHAREDTWO-SHARER").await;
        seed_user(&pool, "TEST-GROUPS-SHAREDTWO-VIEWER").await;
        let train_id = seed_train_subscription(&pool, "TEST-GROUPS-SHAREDTWO-SHARER").await;
        let mut group_ids = Vec::new();
        for name in ["Shared Two A", "Shared Two B"] {
            let group_id = create_group(&pool, name, "TEST-GROUPS-SHAREDTWO-SHARER")
                .await
                .expect("create group");
            sqlx::query(
                "INSERT INTO group_members (group_id, user_id, role) VALUES ($1, $2, 'member')",
            )
            .bind(&group_id)
            .bind("TEST-GROUPS-SHAREDTWO-VIEWER")
            .execute(&pool)
            .await
            .expect("seed member");
            add_train_to_group(&pool, &group_id, train_id, "TEST-GROUPS-SHAREDTWO-SHARER")
                .await
                .expect("add");
            group_ids.push(group_id);
        }

        let shared = list_shared_trains_for_user(&pool, "TEST-GROUPS-SHAREDTWO-VIEWER")
            .await
            .expect("list shared trains");
        assert_eq!(
            shared.len(),
            2,
            "one row per (group, train) pair, so the frontend can tag the \
             merged row with BOTH group names"
        );
        let mut names: Vec<&str> = shared.iter().map(|t| t.group_name.as_str()).collect();
        names.sort_unstable();
        assert_eq!(names, vec!["Shared Two A", "Shared Two B"]);
        assert!(
            shared.iter().all(|t| t.train_subscription_id == train_id),
            "both rows describe the same underlying subscription"
        );

        sqlx::query("DELETE FROM train_subscriptions WHERE id = $1")
            .bind(train_id)
            .execute(&pool)
            .await
            .ok();
        for group_id in &group_ids {
            sqlx::query("DELETE FROM groups WHERE id = $1")
                .bind(group_id)
                .execute(&pool)
                .await
                .ok();
        }
        cleanup(
            &pool,
            &[
                "TEST-GROUPS-SHAREDTWO-SHARER",
                "TEST-GROUPS-SHAREDTWO-VIEWER",
            ],
        )
        .await;
    }

    // -----------------------------------------------------------------
    // Custom-line group grants.
    // -----------------------------------------------------------------

    /// Seeds one custom line owned by `user_id` through the real write
    /// path (`insert_custom_line`), so the row -- and the `pinned_lines`
    /// row it creates alongside -- is exactly what the app would produce.
    async fn seed_custom_line(pool: &PgPool, user_id: &str, name: &str) -> String {
        crate::data::custom_lines::insert_custom_line(
            pool,
            crate::data::custom_lines::NewCustomLine {
                name: name.to_string(),
                operators: vec!["SW".to_string()],
                stations: vec!["WOK".to_string(), "CLJ".to_string()],
                headcode_prefixes: vec![],
                destination_crs_filter: vec![],
            },
            user_id,
        )
        .await
        .expect("seed a custom line")
        .id
    }

    /// Groups first (cascading their members, trains, invite links and
    /// grants), then each user's custom lines and pins, then the users --
    /// `groups.created_by` and `custom_line_group_grants.granted_by` both
    /// reference `users(id)` with no cascade, so users must go last.
    async fn cleanup_lines_groups_and_users(pool: &PgPool, group_ids: &[&str], user_ids: &[&str]) {
        for id in group_ids {
            sqlx::query("DELETE FROM groups WHERE id = $1")
                .bind(id)
                .execute(pool)
                .await
                .ok();
        }
        for id in user_ids {
            sqlx::query("DELETE FROM custom_lines WHERE user_id = $1")
                .bind(id)
                .execute(pool)
                .await
                .ok();
            sqlx::query("DELETE FROM pinned_lines WHERE user_id = $1")
                .bind(id)
                .execute(pool)
                .await
                .ok();
        }
        cleanup(pool, user_ids).await;
    }

    #[tokio::test]
    #[ignore = "requires a live database; see the plan's Global Constraints for the \
                DATABASE_URL incantation, then run with `cargo test -p api \
                grant_custom_line_rejects_a_line_the_caller_does_not_own -- --ignored \
                --test-threads=1`"]
    async fn grant_custom_line_rejects_a_line_the_caller_does_not_own() {
        // A group's OWNER has no standing whatsoever over a member's
        // private custom line (design §2.3). Proves the refusal really
        // refused, not merely returned `false`: the table is queried
        // directly afterwards.
        let pool = connect().await;
        seed_user(&pool, "TEST-GRANT-ADD-GOWNER-1").await;
        seed_user(&pool, "TEST-GRANT-ADD-STRANGER-1").await;
        let group_id = create_group(&pool, "Grant Add Test 1", "TEST-GRANT-ADD-GOWNER-1")
            .await
            .expect("create group");
        let line_id = seed_custom_line(&pool, "TEST-GRANT-ADD-STRANGER-1", "Grant Add 1").await;

        let granted = grant_custom_line(&pool, &group_id, &line_id, "TEST-GRANT-ADD-GOWNER-1")
            .await
            .expect("grant attempt");
        assert!(!granted);
        let count: (i64,) =
            sqlx::query_as("SELECT COUNT(*) FROM custom_line_group_grants WHERE group_id = $1")
                .bind(&group_id)
                .fetch_one(&pool)
                .await
                .expect("count grants");
        assert_eq!(count.0, 0, "the refused grant must not have been written");

        cleanup_lines_groups_and_users(
            &pool,
            &[&group_id],
            &["TEST-GRANT-ADD-GOWNER-1", "TEST-GRANT-ADD-STRANGER-1"],
        )
        .await;
    }

    #[tokio::test]
    #[ignore = "requires a live database; see the plan's Global Constraints for the \
                DATABASE_URL incantation, then run with `cargo test -p api \
                grant_custom_line_is_idempotent -- --ignored --test-threads=1`"]
    async fn grant_custom_line_is_idempotent() {
        let pool = connect().await;
        seed_user(&pool, "TEST-GRANT-IDEM-OWNER").await;
        let group_id = create_group(&pool, "Grant Idem Test", "TEST-GRANT-IDEM-OWNER")
            .await
            .expect("create group");
        let line_id = seed_custom_line(&pool, "TEST-GRANT-IDEM-OWNER", "Grant Idem").await;

        assert!(
            grant_custom_line(&pool, &group_id, &line_id, "TEST-GRANT-IDEM-OWNER")
                .await
                .expect("first grant")
        );
        assert!(
            grant_custom_line(&pool, &group_id, &line_id, "TEST-GRANT-IDEM-OWNER")
                .await
                .expect("second grant is a no-op, not an error")
        );
        let count: (i64,) =
            sqlx::query_as("SELECT COUNT(*) FROM custom_line_group_grants WHERE group_id = $1")
                .bind(&group_id)
                .fetch_one(&pool)
                .await
                .expect("count grants");
        assert_eq!(count.0, 1);

        cleanup_lines_groups_and_users(&pool, &[&group_id], &["TEST-GRANT-IDEM-OWNER"]).await;
    }

    #[tokio::test]
    #[ignore = "requires a live database; see the plan's Global Constraints for the \
                DATABASE_URL incantation, then run with `cargo test -p api \
                remove_custom_line_grant_a_non_manager_can_only_remove_their_own -- --ignored \
                --test-threads=1`"]
    async fn remove_custom_line_grant_a_non_manager_can_only_remove_their_own() {
        let pool = connect().await;
        seed_user(&pool, "TEST-GRANT-RM-GOWNER").await;
        seed_user(&pool, "TEST-GRANT-RM-SHARER").await;
        seed_user(&pool, "TEST-GRANT-RM-BYSTANDER").await;
        let group_id = create_group(&pool, "Grant Remove Test", "TEST-GRANT-RM-GOWNER")
            .await
            .expect("create group");
        for member in ["TEST-GRANT-RM-SHARER", "TEST-GRANT-RM-BYSTANDER"] {
            sqlx::query(
                "INSERT INTO group_members (group_id, user_id, role) VALUES ($1, $2, 'member')",
            )
            .bind(&group_id)
            .bind(member)
            .execute(&pool)
            .await
            .expect("seed member");
        }
        let line_id = seed_custom_line(&pool, "TEST-GRANT-RM-SHARER", "Grant Remove").await;
        grant_custom_line(&pool, &group_id, &line_id, "TEST-GRANT-RM-SHARER")
            .await
            .expect("grant");

        // A plain member who didn't grant it: refused.
        assert!(!remove_custom_line_grant(
            &pool,
            &group_id,
            &line_id,
            "TEST-GRANT-RM-BYSTANDER",
            false,
        )
        .await
        .expect("bystander remove attempt"));
        // The granter themselves, still a plain member: allowed.
        assert!(
            remove_custom_line_grant(&pool, &group_id, &line_id, "TEST-GRANT-RM-SHARER", false)
                .await
                .expect("sharer remove")
        );

        cleanup_lines_groups_and_users(
            &pool,
            &[&group_id],
            &[
                "TEST-GRANT-RM-GOWNER",
                "TEST-GRANT-RM-SHARER",
                "TEST-GRANT-RM-BYSTANDER",
            ],
        )
        .await;
    }

    #[tokio::test]
    #[ignore = "requires a live database; see the plan's Global Constraints for the \
                DATABASE_URL incantation, then run with `cargo test -p api \
                remove_custom_line_grant_allows_a_manager_to_remove_anyones -- --ignored \
                --test-threads=1`"]
    async fn remove_custom_line_grant_allows_a_manager_to_remove_anyones() {
        let pool = connect().await;
        seed_user(&pool, "TEST-GRANT-RM2-GOWNER").await;
        seed_user(&pool, "TEST-GRANT-RM2-SHARER").await;
        let group_id = create_group(&pool, "Grant Remove Test 2", "TEST-GRANT-RM2-GOWNER")
            .await
            .expect("create group");
        sqlx::query(
            "INSERT INTO group_members (group_id, user_id, role) VALUES ($1, $2, 'member')",
        )
        .bind(&group_id)
        .bind("TEST-GRANT-RM2-SHARER")
        .execute(&pool)
        .await
        .expect("seed member");
        let line_id = seed_custom_line(&pool, "TEST-GRANT-RM2-SHARER", "Grant Remove 2").await;
        grant_custom_line(&pool, &group_id, &line_id, "TEST-GRANT-RM2-SHARER")
            .await
            .expect("grant");

        assert!(
            remove_custom_line_grant(&pool, &group_id, &line_id, "TEST-GRANT-RM2-GOWNER", true)
                .await
                .expect("manager remove")
        );
        // The line itself is completely untouched -- only the group's
        // visibility into it changed (design §2.4).
        let still_there: (i64,) = sqlx::query_as("SELECT COUNT(*) FROM custom_lines WHERE id = $1")
            .bind(&line_id)
            .fetch_one(&pool)
            .await
            .expect("count lines");
        assert_eq!(still_there.0, 1);

        cleanup_lines_groups_and_users(
            &pool,
            &[&group_id],
            &["TEST-GRANT-RM2-GOWNER", "TEST-GRANT-RM2-SHARER"],
        )
        .await;
    }

    #[tokio::test]
    #[ignore = "requires a live database; see the plan's Global Constraints for the \
                DATABASE_URL incantation, then run with `cargo test -p api \
                remove_member_does_not_touch_custom_line_group_grants_even_when_the_departing_member_is_the_grantor \
                -- --ignored --test-threads=1`"]
    async fn remove_member_does_not_touch_custom_line_group_grants_even_when_the_departing_member_is_the_grantor()
     {
        // The direct proof of design §2.7, and the one test here that
        // actively DISPROVES a `group_trains`-shaped intuition rather than
        // confirming one -- so it asserts both halves in the same
        // transaction's aftermath: the departed member's shared TRAIN is
        // pulled (existing behaviour, unchanged) while their granted LINE
        // survives.
        //
        // The reasoning, not just the outcome: `group_trains`' cleanup
        // exists because a shared train's underlying subscription is the
        // departing member's own private row and can vanish the moment
        // they untrack it. A custom line's ownership is completely
        // unaffected by anyone leaving a group -- there is no ownership
        // event here at all, and no successor rule, because
        // `custom_lines.user_id` has no transfer path of any kind. The
        // remaining members' access was a deliberate, still-standing
        // choice by an owner who retains three ways to revoke it.
        let pool = connect().await;
        seed_user(&pool, "TEST-GRANT-LEAVE-GOWNER").await;
        seed_user(&pool, "TEST-GRANT-LEAVE-SHARER").await;
        let group_id = create_group(&pool, "Grant Leave Test", "TEST-GRANT-LEAVE-GOWNER")
            .await
            .expect("create group");
        sqlx::query(
            "INSERT INTO group_members (group_id, user_id, role) VALUES ($1, $2, 'member')",
        )
        .bind(&group_id)
        .bind("TEST-GRANT-LEAVE-SHARER")
        .execute(&pool)
        .await
        .expect("seed member");
        let line_id = seed_custom_line(&pool, "TEST-GRANT-LEAVE-SHARER", "Grant Leave").await;
        grant_custom_line(&pool, &group_id, &line_id, "TEST-GRANT-LEAVE-SHARER")
            .await
            .expect("grant");
        let train_id = seed_train_subscription(&pool, "TEST-GRANT-LEAVE-SHARER").await;
        add_train_to_group(&pool, &group_id, train_id, "TEST-GRANT-LEAVE-SHARER")
            .await
            .expect("share a train too");

        let outcome = remove_member(&pool, &group_id, "TEST-GRANT-LEAVE-SHARER", true)
            .await
            .expect("remove member");
        assert_eq!(outcome, RemoveMemberOutcome::Removed { new_owner: None });

        let grants: (i64,) =
            sqlx::query_as("SELECT COUNT(*) FROM custom_line_group_grants WHERE group_id = $1")
                .bind(&group_id)
                .fetch_one(&pool)
                .await
                .expect("count grants");
        assert_eq!(
            grants.0, 1,
            "the departed grantor's custom-line grant must SURVIVE (§2.7)"
        );
        let trains: (i64,) =
            sqlx::query_as("SELECT COUNT(*) FROM group_trains WHERE group_id = $1")
                .bind(&group_id)
                .fetch_one(&pool)
                .await
                .expect("count trains");
        assert_eq!(
            trains.0, 0,
            "control: the departed member's shared train is still pulled, unchanged"
        );

        sqlx::query("DELETE FROM train_subscriptions WHERE id = $1")
            .bind(train_id)
            .execute(&pool)
            .await
            .ok();
        cleanup_lines_groups_and_users(
            &pool,
            &[&group_id],
            &["TEST-GRANT-LEAVE-GOWNER", "TEST-GRANT-LEAVE-SHARER"],
        )
        .await;
    }

    #[tokio::test]
    #[ignore = "requires a live database; see the plan's Global Constraints for the \
                DATABASE_URL incantation, then run with `cargo test -p api \
                delete_group_cascades_custom_line_group_grants -- --ignored --test-threads=1`"]
    async fn delete_group_cascades_custom_line_group_grants() {
        let pool = connect().await;
        seed_user(&pool, "TEST-GRANT-GDEL-OWNER").await;
        let group_id = create_group(&pool, "Grant Group Delete", "TEST-GRANT-GDEL-OWNER")
            .await
            .expect("create group");
        let line_id = seed_custom_line(&pool, "TEST-GRANT-GDEL-OWNER", "Grant Group Delete").await;
        grant_custom_line(&pool, &group_id, &line_id, "TEST-GRANT-GDEL-OWNER")
            .await
            .expect("grant");

        assert_eq!(
            delete_group(&pool, &group_id, "TEST-GRANT-GDEL-OWNER", None)
                .await
                .expect("delete group"),
            DeleteGroupOutcome::Deleted
        );
        let grants: (i64,) =
            sqlx::query_as("SELECT COUNT(*) FROM custom_line_group_grants WHERE group_id = $1")
                .bind(&group_id)
                .fetch_one(&pool)
                .await
                .expect("count grants");
        assert_eq!(grants.0, 0, "grants should cascade with the group");
        // The line itself outlives the group it was shared into.
        let lines: (i64,) = sqlx::query_as("SELECT COUNT(*) FROM custom_lines WHERE id = $1")
            .bind(&line_id)
            .fetch_one(&pool)
            .await
            .expect("count lines");
        assert_eq!(lines.0, 1);

        cleanup_lines_groups_and_users(&pool, &[&group_id], &["TEST-GRANT-GDEL-OWNER"]).await;
    }

    #[tokio::test]
    #[ignore = "requires a live database; see the plan's Global Constraints for the \
                DATABASE_URL incantation, then run with `cargo test -p api \
                list_shared_custom_lines_for_user_excludes_own_lines_and_other_peoples_groups \
                -- --ignored --test-threads=1`"]
    async fn list_shared_custom_lines_for_user_excludes_own_lines_and_other_peoples_groups() {
        let pool = connect().await;
        seed_user(&pool, "TEST-GRANT-SHARED-SHARER").await;
        seed_user(&pool, "TEST-GRANT-SHARED-VIEWER").await;
        seed_user(&pool, "TEST-GRANT-SHARED-STRANGER").await;
        let group_id = create_group(&pool, "Grant Shared Test", "TEST-GRANT-SHARED-SHARER")
            .await
            .expect("create group");
        sqlx::query(
            "INSERT INTO group_members (group_id, user_id, role) VALUES ($1, $2, 'member')",
        )
        .bind(&group_id)
        .bind("TEST-GRANT-SHARED-VIEWER")
        .execute(&pool)
        .await
        .expect("seed member");
        let sharer_line =
            seed_custom_line(&pool, "TEST-GRANT-SHARED-SHARER", "Grant Shared A").await;
        let viewer_line =
            seed_custom_line(&pool, "TEST-GRANT-SHARED-VIEWER", "Grant Shared B").await;
        grant_custom_line(&pool, &group_id, &sharer_line, "TEST-GRANT-SHARED-SHARER")
            .await
            .expect("grant the sharer's line");
        grant_custom_line(&pool, &group_id, &viewer_line, "TEST-GRANT-SHARED-VIEWER")
            .await
            .expect("grant the viewer's own line");

        let shared = list_shared_custom_lines_for_user(&pool, "TEST-GRANT-SHARED-VIEWER")
            .await
            .expect("list");
        assert_eq!(
            shared.len(),
            1,
            "the viewer's OWN granted line must not come back as a shared one, got {shared:?}"
        );
        assert_eq!(shared[0].line_id, sharer_line);
        assert_eq!(shared[0].group_id, group_id);
        assert_eq!(shared[0].group_name, "Grant Shared Test");
        assert_eq!(shared[0].line_name, "Grant Shared A");
        assert_eq!(
            shared[0].granted_by_name.as_deref(),
            Some("TEST-GRANT-SHARED-SHARER")
        );

        let stranger = list_shared_custom_lines_for_user(&pool, "TEST-GRANT-SHARED-STRANGER")
            .await
            .expect("list for a stranger");
        assert!(
            stranger.is_empty(),
            "a non-member must see nothing from this group, got {stranger:?}"
        );

        cleanup_lines_groups_and_users(
            &pool,
            &[&group_id],
            &[
                "TEST-GRANT-SHARED-SHARER",
                "TEST-GRANT-SHARED-VIEWER",
                "TEST-GRANT-SHARED-STRANGER",
            ],
        )
        .await;
    }

    #[tokio::test]
    #[ignore = "requires a live database; see the plan's Global Constraints for the \
                DATABASE_URL incantation, then run with `cargo test -p api \
                list_group_custom_lines_and_groups_shared_with_line_round_trip -- --ignored \
                --test-threads=1`"]
    async fn list_group_custom_lines_and_groups_shared_with_line_round_trip() {
        let pool = connect().await;
        seed_user(&pool, "TEST-GRANT-LIST-OWNER").await;
        let group_a = create_group(&pool, "Grant List A", "TEST-GRANT-LIST-OWNER")
            .await
            .expect("create group A");
        let group_b = create_group(&pool, "Grant List B", "TEST-GRANT-LIST-OWNER")
            .await
            .expect("create group B");
        let line_id = seed_custom_line(&pool, "TEST-GRANT-LIST-OWNER", "Grant List Line").await;
        for group_id in [&group_a, &group_b] {
            grant_custom_line(&pool, group_id, &line_id, "TEST-GRANT-LIST-OWNER")
                .await
                .expect("grant");
        }

        let in_a = list_group_custom_lines(&pool, &group_a)
            .await
            .expect("list");
        assert_eq!(in_a.len(), 1);
        assert_eq!(in_a[0].line_id, line_id);
        assert_eq!(in_a[0].line_name, "Grant List Line");
        assert_eq!(in_a[0].granted_by_user_id, "TEST-GRANT-LIST-OWNER");
        assert!(in_a[0].granted_by_name.is_some());

        let groups = groups_shared_with_line(&pool, &line_id, "TEST-GRANT-LIST-OWNER")
            .await
            .expect("groups for line");
        let names: Vec<&str> = groups.iter().map(|g| g.name.as_str()).collect();
        assert_eq!(names, vec!["Grant List A", "Grant List B"]);

        // Owner-only at the QUERY level, not just at the route's own
        // `if is_owner` branch: a fellow member of one of these groups
        // must never learn which OTHER groups the line reaches.
        seed_user(&pool, "TEST-GRANT-LIST-MEMBER").await;
        sqlx::query(
            "INSERT INTO group_members (group_id, user_id, role) VALUES ($1, $2, 'member')",
        )
        .bind(&group_a)
        .bind("TEST-GRANT-LIST-MEMBER")
        .execute(&pool)
        .await
        .expect("seed member");
        assert!(
            groups_shared_with_line(&pool, &line_id, "TEST-GRANT-LIST-MEMBER")
                .await
                .expect("groups for a non-owner")
                .is_empty(),
            "a granted member must get nothing back from this query"
        );

        cleanup_lines_groups_and_users(
            &pool,
            &[&group_a, &group_b],
            &["TEST-GRANT-LIST-OWNER", "TEST-GRANT-LIST-MEMBER"],
        )
        .await;
    }

    #[tokio::test]
    #[ignore = "requires a live database; run with `DATABASE_URL=... cargo test -p api \
                groups_journey_shared_with_is_owner_only_and_member_scoped -- --ignored \
                --test-threads=1`"]
    async fn groups_journey_shared_with_is_owner_only_and_member_scoped() {
        let owner = "TEST-JOURNEY-SHARED-WITH-OWNER";
        let member = "TEST-JOURNEY-SHARED-WITH-MEMBER";
        let pool = connect().await;
        seed_user(&pool, owner).await;
        seed_user(&pool, member).await;
        let group_b = create_group(&pool, "Journey Shared B", owner)
            .await
            .expect("create group B");
        let group_a = create_group(&pool, "Journey Shared A", owner)
            .await
            .expect("create group A");
        let unshared = create_group(&pool, "Journey Not Shared", owner)
            .await
            .expect("create unshared group");
        sqlx::query(
            "INSERT INTO group_members (group_id, user_id, role) VALUES ($1, $2, 'member')",
        )
        .bind(&group_a)
        .bind(member)
        .execute(&pool)
        .await
        .expect("seed member");
        let journey_id: i64 =
            sqlx::query_scalar("INSERT INTO journeys (user_id) VALUES ($1) RETURNING id")
                .bind(owner)
                .fetch_one(&pool)
                .await
                .expect("seed journey");
        for group in [&group_b, &group_a] {
            assert!(
                add_journey_to_group(&pool, group, journey_id, owner)
                    .await
                    .expect("share")
            );
        }
        // Sharing twice is a no-op, so the list still has each group once.
        assert!(
            add_journey_to_group(&pool, &group_a, journey_id, owner)
                .await
                .expect("share again")
        );

        let names: Vec<String> = groups_journey_shared_with(&pool, journey_id, owner)
            .await
            .expect("owner list")
            .into_iter()
            .map(|g| g.name)
            .collect();
        assert_eq!(names, vec!["Journey Shared A", "Journey Shared B"]);

        // Owner-only in the query: a fellow member of one group learns
        // nothing, not even that group.
        assert!(
            groups_journey_shared_with(&pool, journey_id, member)
                .await
                .expect("member list")
                .is_empty(),
            "a fellow member must get nothing back from this query"
        );

        // Unsharing drops it from the list.
        assert!(
            remove_journey_from_group(&pool, &group_a, journey_id, owner, false)
                .await
                .expect("unshare")
        );
        let names: Vec<String> = groups_journey_shared_with(&pool, journey_id, owner)
            .await
            .expect("owner list")
            .into_iter()
            .map(|g| g.name)
            .collect();
        assert_eq!(names, vec!["Journey Shared B"]);

        // A group the owner is no longer in is not listed.
        sqlx::query("DELETE FROM group_members WHERE group_id = $1 AND user_id = $2")
            .bind(&group_b)
            .bind(owner)
            .execute(&pool)
            .await
            .expect("owner leaves B without the share cleanup");
        assert!(
            groups_journey_shared_with(&pool, journey_id, owner)
                .await
                .expect("owner list")
                .is_empty(),
            "a group the owner has left must not be listed"
        );

        sqlx::query("DELETE FROM group_journeys WHERE journey_id = $1")
            .bind(journey_id)
            .execute(&pool)
            .await
            .expect("cleanup shares");
        sqlx::query("DELETE FROM journeys WHERE id = $1")
            .bind(journey_id)
            .execute(&pool)
            .await
            .expect("cleanup journey");
        cleanup_lines_groups_and_users(&pool, &[&group_a, &group_b, &unshared], &[owner, member])
            .await;
    }

    /// The role predicates live in the mutating statements: a caller who
    /// is not (or no longer) the right role changes nothing, whatever the
    /// route checked beforehand.
    #[tokio::test]
    #[ignore = "requires a live database; run with `DATABASE_URL=... cargo test -p api \
                group_mutations_carry_their_role_predicate -- --ignored --test-threads=1`"]
    async fn group_mutations_carry_their_role_predicate() {
        let owner = "TEST-GROUPS-PRED-OWNER";
        let admin = "TEST-GROUPS-PRED-ADMIN";
        let member = "TEST-GROUPS-PRED-MEMBER";
        let pool = connect().await;
        for user in [owner, admin, member] {
            seed_user(&pool, user).await;
        }
        let group_id = create_group(&pool, "Predicate Test", owner)
            .await
            .expect("create group");
        for (user, role) in [(admin, "admin"), (member, "member")] {
            sqlx::query("INSERT INTO group_members (group_id, user_id, role) VALUES ($1, $2, $3)")
                .bind(&group_id)
                .bind(user)
                .bind(role)
                .execute(&pool)
                .await
                .expect("seed member");
        }

        // A plain member renames, revokes and rotates nothing.
        assert!(
            !rename_group(&pool, &group_id, member, "Nope")
                .await
                .unwrap()
        );
        assert!(!revoke_invite_link(&pool, &group_id, member).await.unwrap());
        let err = rotate_invite_link(&pool, &group_id, member)
            .await
            .expect_err("a member may not rotate");
        assert!(err.downcast_ref::<NotPermitted>().is_some());
        // An admin renames but neither deletes, promotes nor demotes.
        assert!(
            rename_group(&pool, &group_id, admin, "Renamed")
                .await
                .unwrap()
        );
        assert_eq!(
            delete_group(&pool, &group_id, admin, None).await.unwrap(),
            DeleteGroupOutcome::NotFound
        );
        // A non-owner learns nothing about the member count either.
        assert_eq!(
            delete_group(&pool, &group_id, admin, Some(99))
                .await
                .unwrap(),
            DeleteGroupOutcome::NotFound
        );
        assert!(
            !promote_to_admin(&pool, &group_id, admin, member)
                .await
                .unwrap()
        );
        assert!(
            !demote_to_member(&pool, &group_id, admin, admin)
                .await
                .unwrap()
        );
        // The owner does all of it.
        assert!(
            promote_to_admin(&pool, &group_id, owner, member)
                .await
                .unwrap()
        );
        assert!(
            demote_to_member(&pool, &group_id, owner, member)
                .await
                .unwrap()
        );
        // The owner, an admin and a member: a stale count refuses and
        // names the current one, the right count deletes.
        assert_eq!(
            delete_group(&pool, &group_id, owner, Some(1))
                .await
                .unwrap(),
            DeleteGroupOutcome::Changed { member_count: 3 }
        );
        assert_eq!(
            delete_group(&pool, &group_id, owner, Some(3))
                .await
                .unwrap(),
            DeleteGroupOutcome::Deleted
        );
        assert_eq!(
            delete_group(&pool, &group_id, owner, None).await.unwrap(),
            DeleteGroupOutcome::NotFound
        );

        cleanup(&pool, &[owner, admin, member]).await;
    }
}

#[cfg(test)]
mod custom_line_grant_wire_shape_tests {
    use super::*;

    /// Pins `GroupCustomLine`'s exact JSON key set, for the same reason
    /// `group_train_json_never_includes_ticket_or_notification_fields`
    /// pins `GroupTrain`'s: this shape crosses a privacy boundary (it
    /// reaches every member of a group, for a line only one of them owns),
    /// so a field added here by accident is exactly the failure that
    /// matters. In particular it must never grow a `grantedByEmail` field,
    /// or any other raw-email one: `GroupCustomLine::from` collapses the
    /// sharer down to `users::MemberDisplay` (name, else username, else
    /// nothing plus an opaque tag) precisely so that an email address can
    /// never become one member's label shown to the rest of a group.
    #[test]
    fn group_custom_line_json_is_identity_and_attribution_only() {
        let value = serde_json::to_value(GroupCustomLine {
            line_id: "custom-my-commute".to_string(),
            line_name: "My Commute".to_string(),
            granted_by: None,
            granted_by_member_id: None,
            granted_by_is_me: false,
            granted_by_user_id: "user-1".to_string(),
            granted_by_name: Some("Alex".to_string()),
            granted_by_tag: None,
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
                "grantedBy",
                "grantedByIsMe",
                "grantedByMemberId",
                "grantedByName",
                "grantedByTag",
                "lineId",
                "lineName"
            ]
        );
    }

    /// `SharedCustomLine` is `GroupCustomLine` plus exactly
    /// `groupId`/`groupName` -- this shape is strictly MORE exposed (it
    /// reaches a member on the home page without them opening the group at
    /// all), so no future edit may widen it past what the group page
    /// already shows the same member.
    #[test]
    fn shared_custom_line_json_is_group_custom_line_plus_group_attribution() {
        let value = serde_json::to_value(SharedCustomLine {
            group_id: "group-1".to_string(),
            group_name: "Family".to_string(),
            line_id: "custom-my-commute".to_string(),
            line_name: "My Commute".to_string(),
            granted_by: None,
            granted_by_member_id: None,
            granted_by_is_me: false,
            granted_by_user_id: "user-1".to_string(),
            granted_by_name: Some("Alex".to_string()),
            granted_by_tag: None,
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
                "grantedBy",
                "grantedByIsMe",
                "grantedByMemberId",
                "grantedByName",
                "grantedByTag",
                "groupId",
                "groupName",
                "lineId",
                "lineName",
            ]
        );
    }

    /// The same `users::display_label` collapse every other attribution
    /// field in this module applies: `name`, else `username`, else
    /// nothing -- a blank is not a name, and an email address is never a
    /// label shown to the rest of a group, whichever claim it arrived in.
    #[test]
    fn granted_by_name_falls_back_to_username_and_never_to_an_email() {
        let row = |name: Option<&str>, username: Option<&str>| GroupCustomLineRow {
            group_id: "group-1".to_string(),
            line_id: "custom-x".to_string(),
            line_name: "X".to_string(),
            granted_by: "user-1".to_string(),
            granted_by_name: name.map(str::to_string),
            granted_by_username: username.map(str::to_string),
        };
        assert_eq!(
            GroupCustomLine::from(row(Some("Alex"), Some("alex"))).granted_by_name,
            Some("Alex".to_string())
        );
        assert_eq!(
            GroupCustomLine::from(row(None, Some("alex"))).granted_by_name,
            Some("alex".to_string())
        );
        assert_eq!(
            GroupCustomLine::from(row(Some("   "), Some("alex"))).granted_by_name,
            Some("alex".to_string()),
            "a blank name is not a name"
        );
        assert_eq!(
            GroupCustomLine::from(row(Some("alex@example.com"), Some("alex"))).granted_by_name,
            Some("alex".to_string()),
            "an email address in the name claim must not become the label"
        );
        assert_eq!(
            GroupCustomLine::from(row(Some("alex@example.com"), None)).granted_by_name,
            None,
            "with no usable non-email label at all, nothing is shown"
        );
        assert_eq!(GroupCustomLine::from(row(None, None)).granted_by_name, None);
    }

    /// The tag appears exactly when the label doesn't -- same contract
    /// `GroupTrain`/`GroupMember` already hold, so a group whose `IdP` can
    /// name nobody still tells one member's shared line from another's
    /// without revealing anything about either person.
    #[test]
    fn granted_by_tag_is_set_only_when_there_is_no_showable_name() {
        let row = |name: Option<&str>| GroupCustomLineRow {
            group_id: "group-1".to_string(),
            line_id: "custom-x".to_string(),
            line_name: "X".to_string(),
            granted_by: "user-1".to_string(),
            granted_by_name: name.map(str::to_string),
            granted_by_username: None,
        };
        assert_eq!(
            GroupCustomLine::from(row(Some("Alex"))).granted_by_tag,
            None
        );
        let unnameable = GroupCustomLine::from(row(None));
        assert_eq!(unnameable.granted_by_name, None);
        assert!(
            unnameable
                .granted_by_tag
                .is_some_and(|tag| tag.len() == 6 && tag.chars().all(|c| c.is_ascii_hexdigit())),
            "an unnameable sharer gets the same six-hex-character tag every other shape uses"
        );
    }
}

#[cfg(test)]
mod group_train_wire_shape_tests {
    use super::*;

    /// Pins the exact JSON keys `GroupTrain` serializes to. A future edit
    /// that tacks on a ticket-related or `notificationsEnabled`/exact-
    /// `trackedAt` field -- the spec §4 hard constraint -- fails this test
    /// immediately, rather than only being caught by manual review.
    #[test]
    fn group_train_json_never_includes_ticket_or_notification_fields() {
        let train = GroupTrain {
            train_subscription_id: 1,
            train_subscription_public_id: "t_00000000000000000000000000000001".to_string(),
            pin_origin_crs: Some("WOK".to_string()),
            pin_destination_crs: None,
            pin_origin_name: Some("Woking".to_string()),
            pin_destination_name: None,
            pin_scheduled_departure: None,
            service_date: "2026-09-11".parse().unwrap(),
            resolution_status: "pending".to_string(),
            train_uid: None,
            status: None,
            delay_minutes: None,
            delay_basis: None,
            delay_provisional: false,
            trains_id: None,
            working_delay_minutes: None,
            custom_name: None,
            added_by: None,
            added_by_member_id: None,
            added_by_is_me: false,
            added_by_user_id: "user-1".to_string(),
            added_by_name: Some("Alex".to_string()),
            added_by_tag: None,
            service: crate::data::schedule_services::ServiceModeFields::default(),
            timetable_on_row: false,
            tracking_phase: None,
            first_report_expected_at: None,
            irish_train: None,
        };
        let value = serde_json::to_value(&train).expect("serialize");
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
                "addedBy",
                "addedByIsMe",
                "addedByMemberId",
                "addedByName",
                "addedByTag",
                "customName",
                "delayBasis",
                "delayMinutes",
                "delayProvisional",
                "firstReportExpectedAt",
                "irishTrain",
                "liveTracking",
                "pinDestinationCrs",
                "pinDestinationName",
                "pinOriginCrs",
                "pinOriginName",
                "pinScheduledDeparture",
                "resolutionStatus",
                "serviceDate",
                "serviceMode",
                "status",
                "trackingPhase",
                "trainSubscriptionId",
                "trainSubscriptionPublicId",
                "trainUid",
            ]
        );
    }

    fn group_journey() -> GroupJourney {
        GroupJourney {
            journey_id: 1,
            journey_public_id: "j_00000000000000000000000000000001".to_string(),
            custom_name: None,
            leg_count: 2,
            pin_origin_crs: None,
            pin_destination_crs: None,
            pin_origin_name: None,
            pin_destination_name: None,
            pin_scheduled_departure: None,
            first_origin_crs: None,
            first_origin_name: Some("Home".to_string()),
            last_destination_crs: None,
            last_destination_name: Some("Work".to_string()),
            service_date: "2026-10-21".parse().unwrap(),
            resolution_status: None,
            train_uid: None,
            status: None,
            delay_minutes: None,
            delay_basis: None,
            delay_provisional: false,
            trains_id: None,
            working_delay_minutes: None,
            added_by: None,
            added_by_member_id: None,
            added_by_is_me: false,
            added_by_user_id: "user-1".to_string(),
            added_by_name: Some("Alex".to_string()),
            added_by_tag: None,
            service: crate::data::schedule_services::OptionalServiceModeFields(None),
            timetable_on_row: false,
            tracking_phase: None,
            first_report_expected_at: None,
            irish_train: None,
            train_detail: None,
            snapshot_at: None,
            snapshot_kept: false,
            snapshot_delay_minutes: None,
            arrived_at_destination: false,
            arrived_at: None,
            leg_service_date: "2026-10-21".parse().unwrap(),
            leg: SummarisedLeg::default(),
            kind: "untracked".to_string(),
            transit_mode: Some("walk".to_string()),
            planned_departure: Some("2026-10-21T08:00:00Z".parse().unwrap()),
            planned_arrival: Some("2026-10-21T08:10:00Z".parse().unwrap()),
            untracked_status: Some(crate::data::journeys::UntrackedStatus::Planned),
            following: false,
        }
    }

    fn keys_of(value: &serde_json::Value) -> Vec<String> {
        let mut keys: Vec<String> = value.as_object().expect("object").keys().cloned().collect();
        keys.sort_unstable();
        keys
    }

    /// `GroupJourney`'s exact keys, with the 2026-10-20 leg and phase
    /// fields. An untracked or open leg has no `serviceMode`/`liveTracking`
    /// at all, rather than a made-up `train`.
    #[test]
    fn group_journey_json_keys() {
        let untracked = serde_json::to_value(group_journey()).expect("serialize");
        assert_eq!(
            keys_of(&untracked),
            vec![
                "addedBy",
                "addedByIsMe",
                "addedByMemberId",
                "addedByName",
                "addedByTag",
                "arrivedAt",
                "arrivedAtDestination",
                "customName",
                "delayBasis",
                "delayMinutes",
                "delayProvisional",
                "firstOriginCrs",
                "firstOriginName",
                "firstReportExpectedAt",
                "following",
                "irishTrain",
                "journeyId",
                "journeyPublicId",
                "kind",
                "lastDestinationCrs",
                "lastDestinationName",
                "legCount",
                "legServiceDate",
                "pinDestinationCrs",
                "pinDestinationName",
                "pinOriginCrs",
                "pinOriginName",
                "pinScheduledDeparture",
                "plannedArrival",
                "plannedDeparture",
                "resolutionStatus",
                "serviceDate",
                "snapshotAt",
                "status",
                "trackingPhase",
                "trainDetail",
                "trainUid",
                "transitMode",
                "untrackedStatus",
            ]
        );
        assert_eq!(untracked["untrackedStatus"], "planned");
        let bus = GroupJourney {
            service: crate::data::schedule_services::OptionalServiceModeFields(Some(
                crate::data::schedule_services::ServiceModeFields(
                    crate::data::schedule_services::ServiceMode::Bus,
                ),
            )),
            ..group_journey()
        };
        let bus = serde_json::to_value(bus).expect("serialize");
        assert_eq!(bus["serviceMode"], "bus");
        assert_eq!(bus["liveTracking"], false);
    }

    /// The shared-groups spec's "Never shown" list, after the 2026-10-20
    /// phase and leg fields: no row shape gains a tracked-at or added-at
    /// time, a ticket, or the owner's notification setting, however its
    /// new fields are filled.
    #[test]
    #[expect(
        clippy::too_many_lines,
        reason = "all four row shapes, every field spelled out"
    )]
    fn the_phase_fields_widen_nothing_past_the_never_shown_list() {
        let phase = Some(crate::data::tracking_phase::TrackingPhase::Planned);
        let expected = Some("2026-10-21T07:15:00Z".parse().unwrap());
        let train = GroupTrain {
            train_subscription_id: 1,
            train_subscription_public_id: "t_00000000000000000000000000000001".to_string(),
            pin_origin_crs: None,
            pin_destination_crs: None,
            pin_origin_name: None,
            pin_destination_name: None,
            pin_scheduled_departure: None,
            service_date: "2026-10-21".parse().unwrap(),
            resolution_status: "schedule_matched".to_string(),
            train_uid: Some("P00001".to_string()),
            status: None,
            delay_minutes: None,
            delay_basis: None,
            delay_provisional: false,
            trains_id: Some(1),
            working_delay_minutes: None,
            custom_name: None,
            added_by: None,
            added_by_member_id: None,
            added_by_is_me: false,
            added_by_user_id: "user-1".to_string(),
            added_by_name: None,
            added_by_tag: None,
            service: crate::data::schedule_services::ServiceModeFields::default(),
            timetable_on_row: true,
            tracking_phase: phase,
            first_report_expected_at: expected,
            irish_train: None,
        };
        let shared = SharedTrain {
            group_id: "group-1".to_string(),
            group_name: "Family".to_string(),
            train_subscription_id: train.train_subscription_id,
            train_subscription_public_id: train.train_subscription_public_id.clone(),
            pin_origin_crs: None,
            pin_destination_crs: None,
            pin_origin_name: None,
            pin_destination_name: None,
            pin_scheduled_departure: None,
            service_date: train.service_date,
            resolution_status: train.resolution_status.clone(),
            train_uid: train.train_uid.clone(),
            status: None,
            delay_minutes: None,
            delay_basis: None,
            delay_provisional: false,
            trains_id: Some(1),
            working_delay_minutes: None,
            custom_name: None,
            added_by: None,
            added_by_member_id: None,
            added_by_is_me: false,
            added_by_user_id: "user-1".to_string(),
            added_by_name: None,
            added_by_tag: None,
            service: train.service,
            timetable_on_row: true,
            tracking_phase: phase,
            first_report_expected_at: expected,
            irish_train: None,
        };
        let journey = GroupJourney {
            kind: "train".to_string(),
            transit_mode: None,
            planned_departure: None,
            planned_arrival: None,
            untracked_status: None,
            resolution_status: Some("resolved".to_string()),
            train_uid: Some("P00001".to_string()),
            service: crate::data::schedule_services::OptionalServiceModeFields(Some(train.service)),
            timetable_on_row: true,
            tracking_phase: phase,
            first_report_expected_at: expected,
            ..group_journey()
        };
        let shared_journey = SharedJourney {
            group_id: "group-1".to_string(),
            group_name: "Family".to_string(),
            journey_id: journey.journey_id,
            journey_public_id: journey.journey_public_id.clone(),
            custom_name: None,
            leg_count: journey.leg_count,
            pin_origin_crs: None,
            pin_destination_crs: None,
            pin_origin_name: None,
            pin_destination_name: None,
            pin_scheduled_departure: None,
            first_origin_crs: None,
            first_origin_name: None,
            last_destination_crs: None,
            last_destination_name: None,
            service_date: journey.service_date,
            resolution_status: journey.resolution_status.clone(),
            train_uid: journey.train_uid.clone(),
            status: None,
            delay_minutes: None,
            delay_basis: None,
            delay_provisional: false,
            trains_id: None,
            working_delay_minutes: None,
            added_by: None,
            added_by_member_id: None,
            added_by_is_me: false,
            added_by_user_id: "user-1".to_string(),
            added_by_name: None,
            added_by_tag: None,
            service: journey.service,
            timetable_on_row: true,
            tracking_phase: phase,
            first_report_expected_at: expected,
            irish_train: None,
            train_detail: None,
            snapshot_at: None,
            snapshot_kept: false,
            snapshot_delay_minutes: None,
            arrived_at_destination: false,
            arrived_at: None,
            leg_service_date: journey.leg_service_date,
            leg: SummarisedLeg::default(),
            kind: "train".to_string(),
            transit_mode: None,
            planned_departure: None,
            planned_arrival: None,
            untracked_status: None,
            following: false,
        };
        for value in [
            serde_json::to_value(&train).unwrap(),
            serde_json::to_value(&shared).unwrap(),
            serde_json::to_value(&journey).unwrap(),
            serde_json::to_value(&shared_journey).unwrap(),
        ] {
            assert_eq!(value["trackingPhase"], "planned");
            assert_eq!(value["serviceMode"], "train");
            for key in keys_of(&value) {
                let lower = key.to_ascii_lowercase();
                assert!(
                    !(lower.contains("ticket")
                        || lower.contains("notification")
                        || lower == "trackedat"
                        || lower == "addedat"
                        || lower.contains("timetableonrow")),
                    "{key} must never be on a group or shared row"
                );
            }
        }
        // The shared list's journey row is the group's own row and which
        // group it came through, nothing more.
        let mut expected_keys = keys_of(&serde_json::to_value(&journey).unwrap());
        expected_keys.extend(["groupId".to_string(), "groupName".to_string()]);
        expected_keys.sort_unstable();
        assert_eq!(
            keys_of(&serde_json::to_value(&shared_journey).unwrap()),
            expected_keys
        );
    }
}

#[cfg(test)]
mod shared_train_wire_shape_tests {
    use super::*;

    fn shared_train() -> SharedTrain {
        SharedTrain {
            group_id: "group-1".to_string(),
            group_name: "Family".to_string(),
            train_subscription_id: 1,
            train_subscription_public_id: "t_00000000000000000000000000000001".to_string(),
            pin_origin_crs: Some("WOK".to_string()),
            pin_destination_crs: None,
            pin_origin_name: Some("Woking".to_string()),
            pin_destination_name: None,
            pin_scheduled_departure: None,
            service_date: "2026-09-11".parse().unwrap(),
            resolution_status: "pending".to_string(),
            train_uid: None,
            status: None,
            delay_minutes: None,
            delay_basis: None,
            delay_provisional: false,
            trains_id: None,
            working_delay_minutes: None,
            custom_name: None,
            added_by: None,
            added_by_member_id: None,
            added_by_is_me: false,
            added_by_user_id: "user-1".to_string(),
            added_by_name: Some("Alex".to_string()),
            added_by_tag: None,
            service: crate::data::schedule_services::ServiceModeFields::default(),
            timetable_on_row: false,
            tracking_phase: None,
            first_report_expected_at: None,
            irish_train: None,
        }
    }

    /// Pins the exact JSON keys `SharedTrain` serializes to, for the same
    /// reason `group_train_json_never_includes_ticket_or_notification_fields`
    /// pins `GroupTrain`'s: spec §4's "Never shown" list (tickets,
    /// `notificationsEnabled`, exact `trackedAt`) is a hard constraint, and
    /// this shape reaches a member on `/track/mine` without them opening
    /// the group at all. Identical to `GroupTrain`'s key set plus exactly
    /// `groupId`/`groupName`.
    #[test]
    fn shared_train_json_is_group_train_plus_group_attribution_and_nothing_else() {
        let value = serde_json::to_value(shared_train()).expect("serialize");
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
                "addedBy",
                "addedByIsMe",
                "addedByMemberId",
                "addedByName",
                "addedByTag",
                "customName",
                "delayBasis",
                "delayMinutes",
                "delayProvisional",
                "firstReportExpectedAt",
                "groupId",
                "groupName",
                "irishTrain",
                "liveTracking",
                "pinDestinationCrs",
                "pinDestinationName",
                "pinOriginCrs",
                "pinOriginName",
                "pinScheduledDeparture",
                "resolutionStatus",
                "serviceDate",
                "serviceMode",
                "status",
                "trackingPhase",
                "trainSubscriptionId",
                "trainSubscriptionPublicId",
                "trainUid",
            ]
        );
    }

    /// `added_by_name` collapses `name`, else `username`, else nothing --
    /// the "shared by <who>" half of the row's attribution, and the same
    /// collapse (`users::display_label`) `GroupTrain::from` applies one
    /// struct away. Never the sharer's email: this row reaches a member
    /// who never even opened the group, so if anything it is the LAST
    /// place that should be laxer than the group detail page.
    #[test]
    fn added_by_name_falls_back_to_username_then_to_nothing_but_never_an_email() {
        let row = |name: Option<&str>, username: Option<&str>| SharedTrainRow {
            group_id: "group-1".to_string(),
            group_name: "Family".to_string(),
            train_subscription_id: 1,
            train_subscription_public_id: "t_00000000000000000000000000000001".to_string(),
            pin_origin_crs: None,
            pin_destination_crs: None,
            pin_origin_name: None,
            pin_destination_name: None,
            pin_scheduled_departure: None,
            service_date: "2026-09-11".parse().unwrap(),
            resolution_status: "pending".to_string(),
            train_uid: None,
            status: None,
            delay_minutes: None,
            trains_id: None,
            custom_name: None,
            added_by: "user-1".to_string(),
            added_by_name: name.map(str::to_string),
            added_by_username: username.map(str::to_string),
            timetable_on_row: false,
        };

        assert_eq!(
            SharedTrain::from(row(Some("Alex"), Some("alex"))).added_by_name,
            Some("Alex".to_string())
        );
        assert_eq!(
            SharedTrain::from(row(None, Some("alex"))).added_by_name,
            Some("alex".to_string())
        );
        // Blank, not just absent -- what an IdP with no name on file for
        // the sharer actually sends, and what used to render this row's
        // attribution as "Shared by " with nothing after it.
        assert_eq!(
            SharedTrain::from(row(Some("  "), Some("alex"))).added_by_name,
            Some("alex".to_string())
        );
        assert_eq!(SharedTrain::from(row(None, None)).added_by_name, None);
        assert_eq!(
            SharedTrain::from(row(Some("alex@example.com"), Some("alex@example.com")))
                .added_by_name,
            None
        );
    }
}

#[cfg(test)]
mod group_member_wire_shape_tests {
    use super::*;

    /// Pins the exact JSON keys `GroupMember` serializes to. A future edit
    /// that re-adds a raw `email` field alongside `displayName` would leak
    /// a member's verified email to every other member of the group --
    /// this test fails immediately rather than only being caught by
    /// manual review, mirroring `group_train_json_never_includes_ticket_or_notification_fields`
    /// one struct away.
    #[test]
    fn group_member_json_never_includes_a_raw_email_field() {
        let member = GroupMember {
            user_id: Some("user-1".to_string()),
            member_id: "member-1".to_string(),
            is_me: true,
            display_name: Some("Alex".to_string()),
            display_tag: None,
            role: GroupRole::Member,
            joined_at: "2026-09-11T00:00:00Z".parse().unwrap(),
        };
        let value = serde_json::to_value(&member).expect("serialize");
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
                "displayName",
                "displayTag",
                "isMe",
                "joinedAt",
                "memberId",
                "role",
                "userId"
            ]
        );
    }
}

/// The `users.name` -> display-label collapse both member rows and
/// shared-train attribution go through.
///
/// An identity provider that has no name on file for a user does not
/// necessarily OMIT the `name` claim -- Authentik (whose stock `profile`
/// scope mapping this deployment attaches) returns its `User.name`
/// attribute verbatim, and that attribute defaults to the EMPTY STRING --
/// and `users.name` is written straight from that claim
/// (`data::users::upsert_user`). So a blank name is a real, stored value
/// these two `From` impls have to cope with, not a hypothetical, and
/// `Some("")` is `Some`: it used to be handed to the frontend as the whole
/// label, where `?? 'A member'` doesn't fire either because `""` isn't
/// null. Result: a member row that is just a role badge, and a
/// "Shared by " with nothing after it.
#[cfg(test)]
mod display_name_collapse_tests {
    use super::*;

    fn member_row(name: Option<&str>, username: Option<&str>) -> GroupMemberRow {
        GroupMemberRow {
            group_id: "group-1".to_string(),
            user_id: "user-1".to_string(),
            public_id: "member-1".to_string(),
            name: name.map(str::to_string),
            username: username.map(str::to_string),
            role: "member".to_string(),
            joined_at: "2026-09-11T00:00:00Z".parse().unwrap(),
        }
    }

    fn train_row(name: Option<&str>, username: Option<&str>) -> GroupTrainRow {
        GroupTrainRow {
            group_id: "group-1".to_string(),
            train_subscription_id: 1,
            train_subscription_public_id: "t_00000000000000000000000000000001".to_string(),
            pin_origin_crs: None,
            pin_destination_crs: None,
            pin_origin_name: None,
            pin_destination_name: None,
            pin_scheduled_departure: None,
            service_date: "2026-09-11".parse().unwrap(),
            resolution_status: "pending".to_string(),
            train_uid: None,
            status: None,
            delay_minutes: None,
            trains_id: None,
            custom_name: None,
            added_by: "user-1".to_string(),
            added_by_name: name.map(str::to_string),
            added_by_username: username.map(str::to_string),
            timetable_on_row: false,
        }
    }

    fn shared_row(name: Option<&str>, username: Option<&str>) -> SharedTrainRow {
        SharedTrainRow {
            group_id: "group-1".to_string(),
            group_name: "Family".to_string(),
            train_subscription_id: 1,
            train_subscription_public_id: "t_00000000000000000000000000000001".to_string(),
            pin_origin_crs: None,
            pin_destination_crs: None,
            pin_origin_name: None,
            pin_destination_name: None,
            pin_scheduled_departure: None,
            service_date: "2026-09-11".parse().unwrap(),
            resolution_status: "pending".to_string(),
            train_uid: None,
            status: None,
            delay_minutes: None,
            trains_id: None,
            custom_name: None,
            added_by: "user-1".to_string(),
            added_by_name: name.map(str::to_string),
            added_by_username: username.map(str::to_string),
            timetable_on_row: false,
        }
    }

    #[test]
    fn a_real_name_is_the_members_display_name() {
        let member = GroupMember::from(member_row(Some("Ada Rider"), Some("ada")));
        assert_eq!(member.display_name.as_deref(), Some("Ada Rider"));
    }

    #[test]
    fn a_padded_name_is_trimmed_for_a_member() {
        let member = GroupMember::from(member_row(Some("  Ada Rider  "), None));
        assert_eq!(member.display_name.as_deref(), Some("Ada Rider"));
    }

    /// The reported bug, at the member-list end: a blank name is not a
    /// label. It falls through to the username, and -- with neither on
    /// file -- to `None`, NOT to `Some("")`. `None` is what lets the
    /// frontend's own "A member"/"a member" placeholder fire.
    #[test]
    fn a_blank_name_falls_through_to_the_username_for_a_member() {
        let member = GroupMember::from(member_row(Some(""), Some("ada")));
        assert_eq!(member.display_name.as_deref(), Some("ada"));

        let member = GroupMember::from(member_row(Some("   "), Some("ada")));
        assert_eq!(member.display_name.as_deref(), Some("ada"));
    }

    #[test]
    fn no_name_and_no_username_collapses_to_none_for_a_member() {
        assert_eq!(
            GroupMember::from(member_row(Some(""), Some(""))).display_name,
            None
        );
        assert_eq!(GroupMember::from(member_row(None, None)).display_name, None);
    }

    #[test]
    fn a_real_name_is_the_shared_train_attribution() {
        let train = GroupTrain::from(train_row(Some("Ada Rider"), Some("ada")));
        assert_eq!(train.added_by_name.as_deref(), Some("Ada Rider"));
    }

    #[test]
    fn a_blank_name_falls_through_to_the_username_for_shared_train_attribution() {
        let train = GroupTrain::from(train_row(Some(""), Some("ada")));
        assert_eq!(train.added_by_name.as_deref(), Some("ada"));

        let train = GroupTrain::from(train_row(Some("\t\n"), Some("ada")));
        assert_eq!(train.added_by_name.as_deref(), Some("ada"));
    }

    #[test]
    fn no_name_and_no_username_collapses_to_none_for_shared_train_attribution() {
        assert_eq!(
            GroupTrain::from(train_row(Some(""), None)).added_by_name,
            None
        );
        assert_eq!(GroupTrain::from(train_row(None, None)).added_by_name, None);
    }

    fn detail_row(name: Option<&str>, username: Option<&str>) -> GroupDetailRow {
        GroupDetailRow {
            id: "group-1".to_string(),
            name: "Family".to_string(),
            owner_id: "user-1".to_string(),
            owner_member_id: "member-1".to_string(),
            member_id: "member-2".to_string(),
            owner_name: name.map(str::to_string),
            owner_username: username.map(str::to_string),
            member_count: 2,
            role: "member".to_string(),
        }
    }

    /// `GroupDetail.owner_name` is the fourth cross-user label, and the
    /// one whose only other tests need a live database -- so the collapse
    /// and the tag are pinned here rather than left to the `#[ignore]`d
    /// `db_tests`. Same rule as the other three: a name, else a username,
    /// else nothing at all plus a tag, and never an email.
    #[test]
    fn a_groups_owner_gets_the_same_label_and_tag_treatment_as_its_members() {
        let named = GroupDetail::from(detail_row(Some("Ada Rider"), Some("ada")));
        assert_eq!(named.owner_name.as_deref(), Some("Ada Rider"));
        assert_eq!(named.owner_tag, None);

        let by_username = GroupDetail::from(detail_row(Some(""), Some("ada")));
        assert_eq!(by_username.owner_name.as_deref(), Some("ada"));
        assert_eq!(by_username.owner_tag, None);

        let unnameable = GroupDetail::from(detail_row(
            Some("owner@example.com"),
            Some("owner@example.com"),
        ));
        assert_eq!(unnameable.owner_name, None);
        assert!(unnameable.owner_tag.is_some());

        // And it is the SAME tag the owner's own row in the member list
        // carries -- one user, one tag, wherever they appear.
        let mut member = member_row(Some("owner@example.com"), Some("owner@example.com"));
        member.user_id = "user-1".to_string();
        assert_eq!(unnameable.owner_tag, GroupMember::from(member).display_tag);

        let mut other_owner = detail_row(Some("owner@example.com"), Some("owner@example.com"));
        other_owner.owner_id = "user-2".to_string();
        assert_ne!(
            unnameable.owner_tag,
            GroupDetail::from(other_owner).owner_tag
        );
    }

    /// A member this app CAN name carries no tag at all -- the suffix is
    /// strictly for the placeholder path, and "Ada Rider" must keep
    /// rendering as exactly "Ada Rider".
    #[test]
    fn a_nameable_member_or_sharer_carries_no_tag() {
        assert_eq!(
            GroupMember::from(member_row(Some("Ada Rider"), Some("ada"))).display_tag,
            None
        );
        assert_eq!(
            GroupMember::from(member_row(Some("  "), Some("ada"))).display_tag,
            None
        );
        assert_eq!(
            GroupTrain::from(train_row(None, Some("ada"))).added_by_tag,
            None
        );
    }

    /// The Entra-ID case: `name` and `preferred_username` are BOTH the
    /// user's email-shaped UPN, so neither member can be named and both
    /// rows used to read as the identical "A member" -- leaving an admin
    /// no way to tell which row is whom. The labels are still (correctly)
    /// `None`, but the two rows are now distinguishable.
    #[test]
    fn two_unnameable_members_are_still_told_apart() {
        let row = |user_id: &str, email: &str| {
            let mut row = member_row(Some(email), Some(email));
            row.user_id = user_id.to_string();
            row
        };
        let one = GroupMember::from(row("user-1", "ada@example.com"));
        let two = GroupMember::from(row("user-2", "grace@example.com"));

        assert_eq!(one.display_name, None);
        assert_eq!(two.display_name, None);
        assert!(one.display_tag.is_some());
        assert_ne!(one.display_tag, two.display_tag);
    }

    /// Same for "Shared by ..." attribution, on both of the shapes that
    /// carry it: two sharers the app can't name are two distinguishable
    /// credits, not one indistinguishable one.
    #[test]
    fn two_unnameable_sharers_are_still_told_apart() {
        let row = |user_id: &str| {
            let mut row = train_row(Some(""), Some("upn@example.com"));
            row.added_by = user_id.to_string();
            row
        };
        let one = GroupTrain::from(row("user-1"));
        let two = GroupTrain::from(row("user-2"));
        assert_eq!(one.added_by_name, None);
        assert!(one.added_by_tag.is_some());
        assert_ne!(one.added_by_tag, two.added_by_tag);

        // `SharedTrain` (the `/track/mine` + home-page shape) reaches a
        // member without them opening the group, so it gets the identical
        // treatment rather than a laxer one.
        let shared = |user_id: &str| {
            let mut row = shared_row(Some("upn@example.com"), Some("upn@example.com"));
            row.added_by = user_id.to_string();
            SharedTrain::from(row)
        };
        assert_eq!(shared("user-1").added_by_name, None);
        assert_ne!(shared("user-1").added_by_tag, shared("user-2").added_by_tag);
        assert_eq!(shared("user-1").added_by_tag, shared("user-1").added_by_tag);
    }

    /// DS-534: the tag is per group. One account in two groups wears two
    /// unrelated tags, so the groups' member lists cannot be joined on it.
    #[test]
    fn one_user_has_a_different_tag_in_each_group() {
        let tag_in = |group: &str| {
            let mut member = member_row(Some("upn@example.com"), Some("upn@example.com"));
            member.group_id = group.to_string();
            GroupMember::from(member).display_tag
        };
        assert!(tag_in("group-1").is_some());
        assert_ne!(tag_in("group-1"), tag_in("group-2"));
        assert_eq!(tag_in("group-1"), tag_in("group-1"));
    }

    /// The tag is per-USER-per-group, not per-row: the same person shows the same
    /// suffix in the member list and in every train they shared, which is
    /// the entire point -- "who added this?" has to be answerable by
    /// matching the credit against a row of the member list.
    #[test]
    fn one_user_gets_one_tag_across_the_member_list_and_their_shared_trains() {
        let mut member = member_row(Some("upn@example.com"), Some("upn@example.com"));
        member.user_id = "user-7".to_string();
        let mut train = train_row(Some("upn@example.com"), Some("upn@example.com"));
        train.added_by = "user-7".to_string();

        assert_eq!(
            GroupMember::from(member).display_tag,
            GroupTrain::from(train).added_by_tag
        );
    }

    /// The privacy half of this fix, end to end: neither of these two "who
    /// is this person" labels may ever be a member's email address, and
    /// nor may the tag that now accompanies them -- the serialization
    /// assertions below run with the tag populated (these rows are exactly
    /// the placeholder path) and so cover it too.
    /// Neither query selects `users.email` any more, AND an email arriving
    /// through the fields they DO select -- an `IdP` that puts an address in
    /// `name` or `preferred_username`, which is legal and common -- is
    /// declined by `users::display_label` rather than rendered. What the
    /// group sees instead is the frontend's generic placeholder.
    #[test]
    fn a_member_is_never_attributed_by_email() {
        for row in [
            member_row(Some(""), Some("rider@example.com")),
            member_row(Some("rider@example.com"), None),
            member_row(Some("rider@example.com"), Some("rider@example.com")),
        ] {
            let member = GroupMember::from(row);
            assert_eq!(member.display_name, None);
            let json = serde_json::to_string(&member).expect("serialize");
            assert!(!json.contains('@'), "member JSON leaked an email: {json}");
        }

        for row in [
            train_row(Some(""), Some("rider@example.com")),
            train_row(Some("rider@example.com"), None),
        ] {
            let train = GroupTrain::from(row);
            assert_eq!(train.added_by_name, None);
            let json = serde_json::to_string(&train).expect("serialize");
            assert!(!json.contains('@'), "train JSON leaked an email: {json}");
        }
    }
}
