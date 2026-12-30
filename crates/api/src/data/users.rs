//! Queries for `users`/`sessions`/`oidc_login_state` -- the tables Task
//! 1's migration creates. See
//! docs/superpowers/specs/2026-08-28-user-accounts-sso-design.md's Data
//! model section.

use anyhow::Result;
use sqlx::PgPool;

use crate::auth::oidc::OidcIdentity;

/// A claim that is PRESENT but blank (`""`, or whitespace only) carries
/// exactly as much information as an absent one, and every consumer of
/// `users.name`/`users.username` in this app treats "absent" as "fall back to
/// something else" -- so the two have to be made indistinguishable here,
/// at the boundary, rather than at each of those consumers.
///
/// This is not hypothetical: an identity provider with no name on file for
/// a user generally sends `"name": ""` rather than omitting the claim
/// (Authentik's own `profile` scope mapping returns the user's `name`
/// attribute verbatim, and that attribute is optional and defaults to the
/// empty string). Stored raw, that empty string answers every
/// `Option`-shaped "does this user have a name?" downstream with a
/// confident yes -- `Some("")` is `Some`, and `"" ?? placeholder` is `""`
/// -- and so gets rendered as the label itself: a group member row that is
/// just a role badge, a "Shared by " with nothing after it, an empty
/// nav-bar label.
///
/// Also trims: a name of `"  Ada  "` is `"Ada"`, never rendered with its
/// padding intact.
///
/// Applied when writing a row (`upsert_user`) and again on the read path
/// that renders a label to OTHER people (`display_label`), so rows stored
/// before any of this normalization existed read the same as rows written
/// today. The remaining read path -- `get_session_with_user`, showing a
/// user their own name in the nav bar -- returns `u.name` raw and leans on
/// the frontend's own `?.trim() ||`; that one is self-view only, so a blank
/// there costs a fallback, not a wrong label shown to someone else.
///
/// `auth::oidc` has its own twin of this, applied one layer earlier while
/// choosing WHICH claim becomes the name/username. Two one-line copies of
/// `trim` + "is it empty" is the deliberate trade against a mutual
/// dependency between these modules, whose production code points one way
/// only (`data::users` -> `auth::oidc`; test code here and there crosses
/// back, to assert the two layers compose). Contrast
/// `auth::oidc::looks_like_email_address`, which is privacy-load-bearing,
/// has to stay identical at both sites, and so is shared outright.
fn non_blank(value: Option<&str>) -> Option<&str> {
    value.map(str::trim).filter(|trimmed| !trimmed.is_empty())
}

/// The one label this app is willing to show OTHER people for a user:
/// their `users.name`, else their `users.username`, else nothing at all.
///
/// Deliberately never the email, which is what the group member list and
/// shared-train attribution used to fall back to. A group is a set of
/// people who may have joined via nothing but a link, and shipping one
/// member's email address to the rest of them is a privacy leak, not a
/// display-name fallback -- so the fallback is the OTHER non-email
/// identifier this app stores: `username`, from the standard
/// `preferred_username` claim (`auth::oidc`). `id` is not a candidate at
/// any point: it is the opaque OIDC subject, not a name.
///
/// `None` -- nothing usable on file -- is the signal for the frontend to
/// render its own generic placeholder ("A member" / "a member") instead,
/// distinguished between users by `MemberDisplay`'s tag.
#[expect(
    clippy::needless_pass_by_value,
    reason = "callers hand over values they no longer need"
)]
pub fn display_label(name: Option<String>, username: Option<String>) -> Option<String> {
    shareable(name.as_deref())
        .or_else(|| shareable(username.as_deref()))
        .map(str::to_string)
}

/// `non_blank`, plus: not an email address.
///
/// Not selecting `users.email` is only half of "never show one member's
/// email to the others" -- the other half is that an `IdP` is perfectly
/// entitled to put an email address in the claims we DO show. Authentik
/// can be configured with a user's email as their username, and plenty of
/// directories set the `name` attribute to the email for accounts created
/// in bulk. A value containing `@` is treated as an email and declined,
/// falling through to the next candidate and ultimately to the generic
/// placeholder: "we can't say who this is" is the correct outcome there,
/// not "here is their email address".
///
/// `@` is a deliberately blunt test: the cost of a false negative -- a
/// leaked email address -- is much higher than the cost of a false
/// positive, which is a member shown as the generic placeholder. The test
/// itself lives in `auth::oidc::looks_like_email_address`, shared with the
/// claim boundary rather than written out twice: `identity_from_claims`
/// uses the SAME predicate to rank an email-shaped claim below a non-email
/// alternative, and the two must agree or the boundary could promote a
/// value this function then silently declines.
///
/// This stays the enforcement point regardless. The boundary only reorders
/// candidates; when every claim the `IdP` sent is email-shaped it still
/// stores one, and this is what refuses to render it.
///
/// Note what that means on some deployments. On Entra ID / Azure AD,
/// `preferred_username` IS the UPN and is therefore email-shaped for
/// essentially every user, so this fallback is inert there by
/// construction, not just occasionally -- everyone without a `name` shows
/// as "A member". That is the intended trade, not a bug to go debugging:
/// the alternative is showing the whole group an address.
fn shareable(value: Option<&str>) -> Option<&str> {
    non_blank(value).filter(|candidate| !crate::auth::oidc::looks_like_email_address(candidate))
}

/// Domain separation for `anonymous_tag`, so the digest this app renders
/// can never coincide with some other digest of the same ids computed for
/// an unrelated purpose (a cache key, an `ETag`) and turn one into an
/// oracle for the other. `v2` (DS-534) added the group to the input: `v1`
/// hashed the account id alone, so one account wore the same tag in every
/// group.
const ANONYMOUS_TAG_DOMAIN: &str = "network-rail-status/member-display-tag/v2:";

/// Six lowercase hex characters that are the same for one user in one
/// group every time and different between users -- the thing that makes
/// two members who BOTH render as the generic placeholder tell apart as
/// "A member (#a1b2c3)" and "A member (#d4e5f6)" rather than as two
/// identical rows.
///
/// Derived from the group's id and `users.id` (the opaque OIDC subject),
/// and from nothing else:
///
/// * Per group (DS-534). The tag used to be a function of the account id
///   alone, so two groups' member lists could be joined on it and it was
///   a stable cross-group identifier now that the account id itself is no
///   longer sent to other members. The group id is a random token, so the
///   same person has an unrelated tag in every group. Everyone who sees a
///   tag already knows the group id; the account id is not shown to them.
/// * Not `group_members.public_id`, on purpose: that row is deleted when a
///   member leaves, but a custom line's grant (`granted_by`) outlives the
///   grantor's membership, and its attribution must still resolve to the
///   same tag as before they left. `(group id, account id)` is on every
///   attributed row, always, and is also stable if the member leaves and
///   is re-added (their tag does not change; only their `memberId` does).
/// * Email, name and username are not inputs, so there is no
///   candidate-email dictionary to run against the tag (the
///   [[feedback-no-email-exposure]] rule applied to the derivation).
/// * SHA-256 truncated to 24 bits is one-way in the only direction that
///   matters: ~16.7M subjects share any given tag, so the tag pins down
///   no individual even for someone who can enumerate subjects.
///
/// Six characters, hex, always rendered inside "(#...)": short enough to
/// scan down a member list, and visibly a machine token rather than a name
/// a reader might mistake for the person's actual one.
///
/// Collisions are possible and harmless: two colliding members render
/// identically, which is exactly the pre-tag behaviour for that pair and
/// no worse -- nothing keys off the tag, it is a display string. The tag
/// space is unchanged at 24 bits (16.7M values), so by the birthday bound
/// a group of ~20 members has roughly a 1-in-90,000 chance of any
/// collision at all, while ~4,800 members in one group would be an
/// even-money bet: comfortable for friend/family-sized groups and not for
/// an org-wide one. Every member's tag changed once when `v2` shipped.
#[expect(
    clippy::format_collect,
    reason = "short strings off the hot path; format! reads clearer"
)]
fn anonymous_tag(group_id: &str, user_id: &str) -> String {
    use sha2::{Digest, Sha256};

    // A NUL between the two ids: neither can contain one, so two
    // different (group, user) pairs can never concatenate to the same input.
    let digest = Sha256::digest(format!("{ANONYMOUS_TAG_DOMAIN}{group_id}\0{user_id}").as_bytes());
    digest[..3]
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

/// What one user looks like to OTHER users: the label if this app has one
/// it is willing to show (`display_label`), and otherwise a tag to
/// distinguish them by (`anonymous_tag`) -- never both, never neither.
///
/// The two are a pair and are built together here rather than at each
/// render site, because "the tag appears only when there is no label" is
/// the property that keeps a real name unsuffixed (a member called Ada
/// renders as "Ada", exactly as before this existed) and it should be
/// impossible for one of the four call sites in `data::groups` to get it
/// subtly wrong on its own.
///
/// The frontend composes the visible string, not this: it owns the
/// placeholder's wording and its capitalisation, which differs by position
/// ("A member (#a1b2c3)" standing alone in a member row, "Shared by a
/// member (#a1b2c3)" mid-sentence). Sending the tag rather than a finished
/// "A member (#a1b2c3)" also keeps `displayName`'s wire contract honest:
/// that field is a person's name or `null`, and a consumer that ignores
/// `displayTag` entirely still behaves exactly as it did before.
pub struct MemberDisplay {
    pub label: Option<String>,
    pub tag: Option<String>,
}

impl MemberDisplay {
    pub fn of(
        name: Option<String>,
        username: Option<String>,
        group_id: &str,
        user_id: &str,
    ) -> Self {
        let label = display_label(name, username);
        let tag = label.is_none().then(|| anonymous_tag(group_id, user_id));
        MemberDisplay { label, tag }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn strings(values: &[&str]) -> Vec<String> {
        values.iter().map(ToString::to_string).collect()
    }

    /// LEG-6: groups outside the allow-list are never stored.
    #[test]
    fn retain_allowed_groups_drops_every_group_nothing_reads() {
        let claim = strings(&[
            "grafana-access",
            "mcp-users",
            "coder-users",
            "ds-admins",
            "mcp-users",
        ]);
        let allowlist = strings(&["ds-admins", "mcp-users", "mcp-live-boards"]);
        assert_eq!(
            retain_allowed_groups(&claim, &allowlist),
            strings(&["mcp-users", "ds-admins"])
        );
    }

    #[test]
    fn retain_allowed_groups_with_an_empty_allowlist_keeps_nothing() {
        assert_eq!(
            retain_allowed_groups(&strings(&["a", "b"]), &[]),
            [] as [String; 0]
        );
    }

    #[test]
    fn non_blank_keeps_a_real_value_but_trims_it() {
        assert_eq!(non_blank(Some("Ada Rider")), Some("Ada Rider"));
        assert_eq!(non_blank(Some("  Ada Rider  ")), Some("Ada Rider"));
    }

    #[test]
    fn non_blank_maps_every_shape_of_blank_onto_none() {
        assert_eq!(non_blank(None), None);
        assert_eq!(non_blank(Some("")), None);
        assert_eq!(non_blank(Some("   ")), None);
        assert_eq!(non_blank(Some("\t\n")), None);
    }

    fn label(name: Option<&str>, username: Option<&str>) -> Option<String> {
        display_label(name.map(str::to_string), username.map(str::to_string))
    }

    #[test]
    fn display_label_prefers_the_name_and_trims_it() {
        assert_eq!(
            label(Some("Ada Rider"), Some("ada")),
            Some("Ada Rider".to_string())
        );
        assert_eq!(
            label(Some("  Ada Rider  "), Some("ada")),
            Some("Ada Rider".to_string())
        );
    }

    /// Half the reported bug: a present-but-blank `name` is not a label.
    /// It used to be treated as one (`Some("")` is `Some`), which is what
    /// rendered an empty member row and a "Shared by " with nothing after
    /// it. It now falls through to the username, exactly as an absent name
    /// does.
    #[test]
    fn display_label_falls_through_a_blank_name_to_the_username() {
        assert_eq!(label(Some(""), Some("ada")), Some("ada".to_string()));
        assert_eq!(label(Some("   "), Some("ada")), Some("ada".to_string()));
        assert_eq!(label(None, Some("  ada  ")), Some("ada".to_string()));
    }

    /// Never an email, and never the opaque `users.id`: with neither a
    /// name nor a username on file there is simply nothing this app is
    /// willing to show other members, and `None` is how it says so.
    #[test]
    fn display_label_is_none_when_neither_is_usable() {
        assert_eq!(label(Some(""), Some("")), None);
        assert_eq!(label(Some("   "), None), None);
        assert_eq!(label(None, None), None);
    }

    /// The other half of "never show one member's email to the rest of the
    /// group": not selecting `users.email` doesn't help if the `IdP` put an
    /// email address in the `name` or `preferred_username` claim instead,
    /// which plenty of directories do.
    #[test]
    fn display_label_declines_an_email_address_in_either_field() {
        assert_eq!(
            label(Some("rider@example.com"), Some("ada")),
            Some("ada".to_string())
        );
        assert_eq!(
            label(Some("Ada Rider"), Some("rider@example.com")),
            Some("Ada Rider".to_string())
        );
        assert_eq!(
            label(Some("rider@example.com"), Some("rider@example.com")),
            None
        );
        assert_eq!(label(None, Some("rider@example.com")), None);
    }

    fn display(name: Option<&str>, username: Option<&str>, user_id: &str) -> MemberDisplay {
        MemberDisplay::of(
            name.map(str::to_string),
            username.map(str::to_string),
            "group-1",
            user_id,
        )
    }

    /// A member with a usable name is completely untouched by the tag: the
    /// label is what it always was, and there is no suffix for anything to
    /// append. Same for the username fallback.
    #[test]
    fn a_member_with_a_real_name_or_username_is_unchanged_and_untagged() {
        let named = display(Some("Ada Rider"), Some("ada"), "user-1");
        assert_eq!(named.label.as_deref(), Some("Ada Rider"));
        assert_eq!(named.tag, None);

        let by_username = display(Some("  "), Some("ada"), "user-1");
        assert_eq!(by_username.label.as_deref(), Some("ada"));
        assert_eq!(by_username.tag, None);
    }

    /// The bug this exists for. On an `IdP` where the username claim IS the
    /// user's email by design (Entra ID's `preferred_username` is the UPN),
    /// every member's name AND username are email-shaped, every label is
    /// declined, and every row used to render as the same "A member" --
    /// leaving an admin no way to tell who added a shared train or who to
    /// remove. Two such members must now differ.
    #[test]
    fn two_members_with_nothing_showable_still_render_differently() {
        let one = display(
            Some("ada@example.com"),
            Some("ada@example.com"),
            "3f2504e0-4f89-11d3-9a0c-0305e82c3301",
        );
        let two = display(
            Some("grace@example.com"),
            Some("grace@example.com"),
            "3f2504e0-4f89-11d3-9a0c-0305e82c3302",
        );

        assert_eq!(one.label, None, "an email is still never a label");
        assert_eq!(two.label, None, "an email is still never a label");
        assert_ne!(one.tag, two.tag);
        assert!(one.tag.is_some() && two.tag.is_some());
    }

    /// Stable across renders, requests and process restarts: it is a pure
    /// function of the user id, with nothing random and nothing
    /// time-varying in it. A member recognised as "(#a1b2c3)" yesterday is
    /// the same "(#a1b2c3)" today.
    #[test]
    fn the_tag_is_stable_for_the_same_user() {
        let first = display(None, None, "user-1").tag;
        let second = display(Some(""), Some("   "), "user-1").tag;
        let third = display(Some("a@b.com"), None, "user-1").tag;
        assert_eq!(first, second);
        assert_eq!(second, third);
        assert_eq!(first, Some(anonymous_tag("group-1", "user-1")));
    }

    /// Short, lowercase hex, and unmistakably not a person's name -- the
    /// row has to read as "anonymous but distinguishable", not as a fake
    /// name for someone.
    #[test]
    fn the_tag_is_six_lowercase_hex_characters() {
        for user_id in ["user-1", "", "3f2504e0-4f89-11d3-9a0c-0305e82c3301", "ß🙂"] {
            let tag = anonymous_tag("group-1", user_id);
            assert_eq!(tag.len(), 6, "tag for {user_id:?} was {tag:?}");
            assert!(
                tag.chars()
                    .all(|c| c.is_ascii_hexdigit() && !c.is_uppercase()),
                "tag for {user_id:?} was {tag:?}"
            );
        }
    }

    /// The derivation takes the opaque user id and NOTHING else. An email
    /// (or a name, or a username) attached to the same user cannot change
    /// the tag, so the tag carries no trace of one: there is nothing for a
    /// "hash the addresses I can guess and compare" attack to compare
    /// against, and the email guard above is not quietly undone by a
    /// suffix that encodes the address it just refused to show.
    #[test]
    fn the_tag_is_derived_from_the_user_id_alone_never_from_email_or_name() {
        let same_user_different_claims = [
            display(None, None, "user-1"),
            display(
                Some("rider@example.com"),
                Some("rider@example.com"),
                "user-1",
            ),
            display(Some("someone.else@example.org"), None, "user-1"),
        ];
        for d in &same_user_different_claims {
            assert_eq!(d.tag, same_user_different_claims[0].tag);
        }

        // And the id itself is not recoverable by looking at the tag: the
        // rendered value is 24 bits of digest, not an encoding of the
        // input, so it is neither the id nor any prefix/suffix of it.
        let user_id = "rider@example.com-as-a-subject";
        let tag = anonymous_tag("group-1", user_id);
        assert!(!tag.contains('@'));
        assert!(!user_id.contains(&tag));
        assert!(!tag.contains("rider"));
    }

    /// DS-534: the same account has an unrelated tag in each group, so two
    /// groups' member lists cannot be joined on it, and the tag does not
    /// depend on anything that changes when a member leaves and is re-added.
    #[test]
    fn the_same_user_has_a_different_tag_in_every_group() {
        let tags: std::collections::HashSet<String> = (0..50)
            .map(|i| anonymous_tag(&format!("group-{i}"), "user-1"))
            .collect();
        assert_eq!(tags.len(), 50);
        assert_eq!(
            anonymous_tag("group-1", "user-1"),
            anonymous_tag("group-1", "user-1")
        );
        // The two ids cannot be shifted across the separator.
        assert_ne!(anonymous_tag("ab", "c"), anonymous_tag("a", "bc"));
    }

    /// Different ids give different tags in the small-group case this is
    /// actually for -- a sanity check that the truncation didn't leave
    /// something degenerate like "always the same three bytes".
    #[test]
    fn nearby_user_ids_do_not_collide() {
        let tags: std::collections::HashSet<String> = (0..50)
            .map(|i| anonymous_tag("group-1", &format!("user-{i}")))
            .collect();
        assert_eq!(tags.len(), 50);
    }
}

#[derive(Debug, Clone, sqlx::FromRow)]
pub struct User {
    pub id: String,
    pub name: Option<String>,
    pub username: Option<String>,
    /// `true` when [`upsert_user`] `INSERTed` this row (a first sign-in),
    /// `false` when it updated an existing one. Feeds the
    /// `distant_signal_api_users_created_total` signup counter.
    pub created: bool,
}

/// LEG-6: the `IdP` `groups` claim cut down to `allowlist` (see
/// `data::config::ServiceArguments::stored_group_allowlist`), in claim
/// order, each group once. Applied before [`upsert_user`] stores the
/// groups, so a group nothing reads is never written.
pub fn retain_allowed_groups(groups: &[String], allowlist: &[String]) -> Vec<String> {
    let mut kept: Vec<String> = Vec::new();
    for group in groups {
        if allowlist.contains(group) && !kept.contains(group) {
            kept.push(group.clone());
        }
    }
    kept
}

/// Suffix of `distant_signal_api_login_missing_name_claims_total`: one per
/// login (new or returning user) whose claims gave neither a name nor a
/// username ([`upsert_user`]). Registered at 0 by
/// `routes::auth::register_user_metrics`.
pub const MISSING_NAME_CLAIMS_METRIC: &str = "api_login_missing_name_claims_total";

/// Creates the user on first login, or updates `name`/`username`/`groups`/
/// `last_login_at` on every return visit -- design doc: "upserted, not
/// just inserted once." `groups` is overwritten wholesale, never merged
/// with what was already stored -- see
/// docs/superpowers/specs/2026-09-02-mcp-server-oauth-access-groups-design.md's
/// Global Constraints: a group removed in Authentik is reflected on the
/// user's very next login.
///
/// `name`/`username` are normalized through `non_blank` on the way in, so a
/// blank claim is never stored as an empty string -- the read side
/// (`display_label`, and the session shape's own name-else-username
/// fallback) then needs no special case for a value this app never writes.
/// The read side normalizes too, for rows written before this
/// normalization existed.
///
/// `name` and `username` (the `preferred_username` claim) mirror what the
/// `IdP` asserts: a present value overwrites the stored one on every login,
/// so a rename at the `IdP` reaches DS at the next login. A MISSING (or
/// blank) claim keeps the last asserted value instead
/// (`COALESCE(EXCLUDED.name, users.name)`): on 2026-11-06 `ds-sso` briefly
/// sent no name claims at all, and the unconditional overwrite this
/// replaced set every returning user's name and username to NULL, so they
/// showed as "A member". A first login without them still stores NULL. The
/// cost is that a name removed at the `IdP` stays here until it sends a
/// new one. A login with neither claim
/// logs a WARN (the user id only) and counts
/// `distant_signal_api_login_missing_name_claims_total`
/// ([`MISSING_NAME_CLAIMS_METRIC`]), which an alert watches.
///
/// No email (2026-09-30: the app stopped requesting the `email` scope).
/// This statement no longer clears the legacy `users.email` column either,
/// so the migration that drops it can run while this build is live.
///
/// `created` comes from `xmax = 0`, true only for a row this statement
/// `INSERTed` (an `ON CONFLICT DO UPDATE` sets `xmax` to this transaction).
pub async fn upsert_user(pool: &PgPool, identity: &OidcIdentity) -> Result<User> {
    let name = non_blank(identity.name.as_deref());
    let username = non_blank(identity.preferred_username.as_deref());
    if name.is_none() && username.is_none() {
        // The user id only: the point is to see the IdP stop sending the
        // claims, and their values would be personal data in the logs.
        tracing::warn!(
            user_id = %identity.sub,
            "login carried no name or username claim; keeping the stored ones"
        );
        metrics::counter!(ds_runtime::metrics::metric_name(MISSING_NAME_CLAIMS_METRIC))
            .increment(1);
    }
    let row = sqlx::query_as::<_, User>(
        "INSERT INTO users (id, name, username, groups, created_at, last_login_at) \
         VALUES ($1, $2, $3, $4, NOW(), NOW()) \
         ON CONFLICT (id) DO UPDATE SET \
            name = COALESCE(EXCLUDED.name, users.name), \
            username = COALESCE(EXCLUDED.username, users.username), \
            groups = EXCLUDED.groups, \
            last_login_at = NOW() \
         RETURNING id, name, username, (xmax = 0) AS created",
    )
    .bind(&identity.sub)
    .bind(name)
    .bind(username)
    .bind(&identity.groups)
    .fetch_one(pool)
    .await?;
    Ok(row)
}

/// `sessions.refresh_token` is deliberately left NULL. The design doc's
/// only use for it is silent ID-token renewal before local session expiry
/// ("Expiry and refresh"), and nothing in this plan implements that -- the
/// column is written by no other path and read by none at all. Storing a
/// live `IdP` credential server-side with zero present consumer is pure
/// added blast radius on a database leak, and the design doc's own Open
/// Question 5 already flags that this schema would hold it in plaintext
/// with no column-encryption precedent anywhere in the repo.
///
/// The column itself stays in the schema, unused, for whoever implements
/// refresh: it is nullable, so nothing needs migrating when that lands,
/// and this is the only INSERT that would have to start binding it.
pub async fn insert_session(
    pool: &PgPool,
    hashed_token: &str,
    user_id: &str,
    ttl_days: i64,
) -> Result<()> {
    sqlx::query(
        "INSERT INTO sessions (id, user_id, refresh_token, created_at, expires_at) \
         VALUES ($1, $2, NULL, NOW(), NOW() + make_interval(days => $3))",
    )
    .bind(hashed_token)
    .bind(user_id)
    .bind(session_ttl_days_i32(ttl_days))
    .execute(pool)
    .await?;
    Ok(())
}

/// [`insert_session`] for a fresh OIDC login, which also DELETES the
/// session the browser was carrying when it started that login (if any),
/// in the same transaction.
///
/// **Why (2026-09-26 "Repeater Signal" review, L6).** Re-login used to just
/// insert a new session and overwrite the browser's cookie. The session
/// that cookie USED to name stayed live server-side for its full
/// `session_ttl_days`, so a copy of the old cookie (a stolen one, or one
/// left on another profile) kept working even though its owner had
/// logged in again. Logging in again now ends the session it replaces, the
/// same way `logout` would have.
///
/// `prior_hashed_token` is deleted regardless of which user it belongs to:
/// the browser is replacing that cookie either way (re-login as the same
/// user, or switching accounts), so nothing can use it after this.
/// Every OTHER session of the user (other devices) is untouched -- that's
/// what `invalidate_all_sessions_and_reissue` ("log out other sessions")
/// is for.
///
/// `authenticated_at` is when the user last authenticated at the login
/// service (the ID token's `auth_time`), if it says. One a little ahead of
/// this clock is kept as now; one further ahead than
/// [`crate::auth::oidc::AUTH_TIME_MAX_AHEAD`] is not kept.
///
/// Returns the owner of the session it deleted, when there was one (for the
/// session-lifecycle log, `crate::session_events`).
pub async fn replace_session(
    pool: &PgPool,
    prior_hashed_token: Option<&str>,
    hashed_token: &str,
    user_id: &str,
    ttl_days: i64,
    authenticated_at: Option<chrono::DateTime<chrono::Utc>>,
) -> Result<Option<String>> {
    let mut tx = pool.begin().await?;
    let mut replaced = None;
    if let Some(prior) = prior_hashed_token {
        replaced = sqlx::query_scalar("DELETE FROM sessions WHERE id = $1 RETURNING user_id")
            .bind(prior)
            .fetch_optional(&mut *tx)
            .await?;
    }
    sqlx::query(
        "INSERT INTO sessions \
             (id, user_id, refresh_token, created_at, expires_at, authenticated_at) \
         VALUES ($1, $2, NULL, NOW(), NOW() + make_interval(days => $3), $4)",
    )
    .bind(hashed_token)
    .bind(user_id)
    .bind(session_ttl_days_i32(ttl_days))
    .bind(believable(authenticated_at, chrono::Utc::now()))
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(replaced)
}

/// Checked `i64` -> `i32` conversion for `ttl_days`, `make_interval(days =>
/// ...)`'s own bind slot (sqlx sends an integer `days` argument as `INT4`).
///
/// This used to be a bare `ttl_days as i32`, a silent-truncation bug: a
/// `session_ttl_days` config value past `i32::MAX` (~5.8 million days --
/// absurd for a real deployment, but not rejected by the config parser,
/// which only requires a valid `i64`) would wrap into an arbitrary,
/// possibly-negative day count instead of erroring, handing a user a
/// session that expires immediately or nonsensically far in the past/future
/// rather than failing the request. `AppState::init` (`crates/api/src/app.rs`)
/// already runs this exact same `i32::try_from` check once at startup --
/// consistent with every other config guard there (`sso_client_secret`
/// non-empty, the `internal_oauth_*` non-empty loop) -- so a bad value is
/// refused before the service ever accepts a request. This is the
/// same check repeated at the point of use: defense in depth, so this
/// function stays correct on its own even if a future caller ever supplies
/// a `ttl_days` that didn't come from `AppState::init`'s validated config,
/// and a `panic!` (not a silent wrap) is the right failure mode for a
/// value that startup validation should already have caught.
fn session_ttl_days_i32(ttl_days: i64) -> i32 {
    i32::try_from(ttl_days).unwrap_or_else(|_| {
        panic!(
            "session_ttl_days ({ttl_days}) does not fit in the 32-bit day count \
             `make_interval(days => ...)` requires -- this should already have been \
             rejected at startup by AppState::init's own i32::try_from(session_ttl_days) \
             check; refusing to silently wrap/truncate it here instead"
        )
    })
}

/// The time [`replace_session`] keeps for this `authenticated_at`.
fn believable(
    authenticated_at: Option<chrono::DateTime<chrono::Utc>>,
    now: chrono::DateTime<chrono::Utc>,
) -> Option<chrono::DateTime<chrono::Utc>> {
    authenticated_at
        .filter(|at| *at - now <= crate::auth::oidc::AUTH_TIME_MAX_AHEAD)
        .map(|at| at.min(now))
}

#[cfg(test)]
mod login_is_recent_tests {
    use super::*;
    use chrono::{Duration, Utc};

    #[test]
    fn a_login_inside_the_window_is_recent_and_one_outside_is_not() {
        let now = Utc::now();
        assert!(login_is_recent(Some(now), now, 15));
        assert!(login_is_recent(Some(now - Duration::minutes(15)), now, 15));
        assert!(!login_is_recent(
            Some(now - Duration::minutes(15) - Duration::seconds(1)),
            now,
            15
        ));
        assert!(!login_is_recent(Some(now - Duration::days(3)), now, 15));
    }

    #[test]
    fn a_login_in_the_future_counts_as_recent() {
        let now = Utc::now();
        assert!(login_is_recent(Some(now + Duration::seconds(5)), now, 15));
    }

    #[test]
    fn a_time_well_ahead_is_not_kept() {
        let now = Utc::now();
        let earlier = now - Duration::hours(1);
        assert_eq!(believable(Some(earlier), now), Some(earlier));
        assert_eq!(believable(Some(now + Duration::seconds(5)), now), Some(now));
        assert_eq!(believable(Some(now + Duration::hours(1)), now), None);
        assert_eq!(believable(None, now), None);
    }

    #[test]
    fn a_login_at_an_unknown_time_is_not_recent() {
        assert!(!login_is_recent(None, Utc::now(), 15));
    }
}

#[cfg(test)]
mod session_ttl_days_i32_tests {
    use super::*;

    #[test]
    fn passes_through_an_ordinary_value_unchanged() {
        assert_eq!(session_ttl_days_i32(14), 14);
    }

    #[test]
    fn passes_through_the_exact_i32_boundary() {
        assert_eq!(session_ttl_days_i32(i64::from(i32::MAX)), i32::MAX);
    }

    #[test]
    #[should_panic(expected = "does not fit in the 32-bit day count")]
    fn panics_loudly_instead_of_silently_truncating_an_out_of_range_value() {
        // Before this fix, `ttl_days as i32` on this exact input silently
        // wrapped to a negative `i32` (`(i32::MAX as i64 + 1) as i32 ==
        // i32::MIN`) instead of erroring -- `make_interval(days =>
        // i32::MIN)` would then hand a brand-new session an `expires_at`
        // far in the PAST, i.e. already-expired the instant it's created.
        let _ = session_ttl_days_i32(i64::from(i32::MAX) + 1);
    }
}

#[derive(Debug, Clone, sqlx::FromRow)]
pub struct SessionUser {
    pub id: String,
    pub name: Option<String>,
    pub username: Option<String>,
    pub groups: Vec<String>,
    /// The user's usage-analytics choice (DS-190), off by default.
    pub analytics_opt_in: bool,
    /// The session's sign-in time, current expiry, and the database's
    /// `NOW()` at lookup: what [`SessionLifetime::extension_due`] needs to
    /// decide whether this request should slide the expiry.
    pub session_created_at: chrono::DateTime<chrono::Utc>,
    pub session_expires_at: chrono::DateTime<chrono::Utc>,
    /// `sessions.authenticated_at`: see [`login_is_recent`].
    pub session_authenticated_at: Option<chrono::DateTime<chrono::Utc>>,
    pub checked_at: chrono::DateTime<chrono::Utc>,
}

/// Looks up a session by its *hashed* token and joins the owning user, but
/// only if it hasn't expired -- an expired row reads back identically to
/// no row at all. Expired rows are additionally, actually deleted (not
/// just excluded from lookups) by `prune_expired_sessions`'s own periodic
/// sweep (`main.rs`'s `session_cleanup_sweep_loop`) -- this function's own
/// `WHERE ... expires_at > NOW()` doesn't depend on that sweep having run
/// recently, it's just what keeps the table from growing without bound.
///
/// Also rejects a session whose `created_at` predates the owning user's
/// own `sessions_invalidated_at` marker (M14/L6, 2026-09-26 Repeater
/// Signal review) -- see that column's own doc comment
/// (`migrations/20260926130000_users_sessions_invalidated_at.sql`) for why
/// this is `>=` rather than `>`, and
/// `invalidate_all_sessions_and_reissue` below for the one path that sets
/// it today. A `NULL` marker (every user who has never triggered a
/// revocation) never rejects anything -- `IS NULL OR ...` short-circuits
/// to "trust every session row normally", matching this table's behavior
/// before this column existed.
pub async fn get_session_with_user(
    pool: &PgPool,
    hashed_token: &str,
) -> Result<Option<SessionUser>> {
    let row = sqlx::query_as::<_, SessionUser>(
        "SELECT u.id, u.name, u.username, u.groups, u.analytics_opt_in, \
                s.created_at AS session_created_at, s.expires_at AS session_expires_at, \
                s.authenticated_at AS session_authenticated_at, NOW() AS checked_at \
         FROM sessions s JOIN users u ON u.id = s.user_id \
         WHERE s.id = $1 AND s.expires_at > NOW() \
           AND (u.sessions_invalidated_at IS NULL OR s.created_at >= u.sessions_invalidated_at)",
    )
    .bind(hashed_token)
    .fetch_optional(pool)
    .await?;
    Ok(row)
}

/// The `sessions` row behind a cookie whose [`get_session_with_user`] lookup
/// found nothing, to say why (`crate::session_events::classify_missing_row`).
/// One read by primary key, run only on that failure path: a live session
/// never reaches it. `None` means no row at all (never existed, revoked,
/// logged out, replaced, or swept after expiry).
pub async fn get_session_row_state(
    pool: &PgPool,
    hashed_token: &str,
) -> Result<Option<crate::session_events::SessionRowState>> {
    let row = sqlx::query_as::<_, crate::session_events::SessionRowState>(
        "SELECT s.user_id, s.created_at, s.expires_at, NOW() AS checked_at, \
                COALESCE(s.created_at < u.sessions_invalidated_at, FALSE) AS invalidated \
         FROM sessions s JOIN users u ON u.id = s.user_id \
         WHERE s.id = $1",
    )
    .bind(hashed_token)
    .fetch_optional(pool)
    .await?;
    Ok(row)
}

/// The sliding-session policy (`session_ttl_days`,
/// `session_extend_throttle_hours`, `session_max_age_days`), checked once at
/// startup by [`SessionLifetime::try_from_config`].
///
/// A session's expiry slides: sign-in sets `expires_at = NOW() + idle`, and
/// an authenticated request moves it to `NOW() + idle` again, but only
///
/// - once it was last moved more than `throttle` ago, so a busy session
///   costs at most one `sessions` write per `throttle`. The last move is
///   `expires_at - idle`, so no column records it: "moved more than
///   `throttle` ago" is `expires_at < NOW() + idle - throttle`. (Lowering
///   `idle` by config just delays the next move until that holds again.)
/// - and never past `created_at + max_age`, the absolute cap: a session
///   used every day still ends `max_age` after sign-in.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SessionLifetime {
    pub idle_days: i32,
    pub extend_throttle_hours: i32,
    pub max_age_days: i32,
}

impl SessionLifetime {
    /// Refuses a policy that can't work: a non-positive idle timeout, a
    /// cap shorter than it (sign-in would already pass the cap), or a
    /// throttle at or past the idle timeout (no live session would ever be
    /// due, so nothing would slide). Called by `AppState::init`, so a bad
    /// value fails the deploy, naming the env var.
    pub fn try_from_config(config: &crate::data::config::ServiceArguments) -> Result<Self> {
        Self::try_new(
            config.session_ttl_days,
            config.session_extend_throttle_hours,
            config.session_max_age_days,
        )
    }

    fn try_new(idle_days: i64, extend_throttle_hours: i64, max_age_days: i64) -> Result<Self> {
        use anyhow::{Context, ensure};
        let idle_days = i32::try_from(idle_days)
            .context("session_ttl_days (SESSION_TTL_DAYS) does not fit in a 32-bit day count")?;
        let max_age_days = i32::try_from(max_age_days).context(
            "session_max_age_days (SESSION_MAX_AGE_DAYS) does not fit in a 32-bit day count",
        )?;
        let extend_throttle_hours = i32::try_from(extend_throttle_hours).context(
            "session_extend_throttle_hours (SESSION_EXTEND_THROTTLE_HOURS) does not fit in a \
             32-bit hour count",
        )?;
        ensure!(
            idle_days > 0,
            "session_ttl_days (SESSION_TTL_DAYS) must be positive"
        );
        ensure!(
            max_age_days >= idle_days,
            "session_max_age_days (SESSION_MAX_AGE_DAYS) must be at least session_ttl_days \
             (SESSION_TTL_DAYS)"
        );
        ensure!(
            extend_throttle_hours >= 0
                && i64::from(extend_throttle_hours) < i64::from(idle_days) * 24,
            "session_extend_throttle_hours (SESSION_EXTEND_THROTTLE_HOURS) must be at least 0 \
             and less than session_ttl_days (SESSION_TTL_DAYS) in hours"
        );
        Ok(Self {
            idle_days,
            extend_throttle_hours,
            max_age_days,
        })
    }

    /// [`Self::try_from_config`] for a config `AppState::init` already
    /// accepted.
    ///
    /// # Panics
    ///
    /// If the config would have failed startup validation.
    #[must_use]
    pub fn from_config(config: &crate::data::config::ServiceArguments) -> Self {
        Self::try_from_config(config).unwrap_or_else(|err| {
            panic!("session lifetime config passed startup validation but is invalid: {err:#}")
        })
    }

    /// The session cookie's `Max-Age`: the absolute cap, which no session
    /// outlives. The server-side expiry, not the cookie, enforces the idle
    /// timeout -- see `routes::auth::session_cookie_max_age_secs` for why.
    #[must_use]
    pub fn cookie_max_age_secs(&self) -> i64 {
        i64::from(self.max_age_days) * 24 * 60 * 60
    }

    /// Whether a request at `now` should slide this session's expiry: the
    /// Rust mirror of [`extend_session`]'s `WHERE`, so a request whose
    /// session isn't due never sends the `UPDATE` at all.
    #[must_use]
    pub fn extension_due(
        &self,
        created_at: chrono::DateTime<chrono::Utc>,
        expires_at: chrono::DateTime<chrono::Utc>,
        now: chrono::DateTime<chrono::Utc>,
    ) -> bool {
        let idle = chrono::Duration::days(i64::from(self.idle_days));
        let throttle = chrono::Duration::hours(i64::from(self.extend_throttle_hours));
        let cap = created_at + chrono::Duration::days(i64::from(self.max_age_days));
        expires_at > now && expires_at < (now + idle - throttle).min(cap)
    }
}

/// Slides a live session's expiry to `NOW() + idle`, capped at
/// `created_at + max_age` (see [`SessionLifetime`]), if it is due. Returns
/// the new expiry, or `None` when nothing was moved.
///
/// One conditional `UPDATE`, so it is safe against concurrent requests on
/// the same session: under READ COMMITTED a second `UPDATE` waits for the
/// first's row lock and then re-checks its `WHERE` against the row the
/// first wrote, which is no longer due, so it moves nothing. It can't bring
/// a session back:
///
/// - an expired row fails `expires_at > NOW()`;
/// - a deleted row (logout, logout-everywhere, re-login, an admin or
///   back-channel revocation) matches nothing;
/// - a row behind its user's `sessions_invalidated_at` marker is skipped,
///   the same check as [`get_session_with_user`] (which would reject it
///   anyway: `created_at` never moves).
pub async fn extend_session(
    pool: &PgPool,
    hashed_token: &str,
    lifetime: SessionLifetime,
) -> Result<Option<chrono::DateTime<chrono::Utc>>> {
    let new_expiry = sqlx::query_scalar::<_, chrono::DateTime<chrono::Utc>>(
        "UPDATE sessions s \
         SET expires_at = LEAST(NOW() + make_interval(days => $2), \
                                s.created_at + make_interval(days => $4)) \
         WHERE s.id = $1 AND s.expires_at > NOW() \
           AND s.expires_at < LEAST( \
                 NOW() + make_interval(days => $2) - make_interval(hours => $3), \
                 s.created_at + make_interval(days => $4)) \
           AND NOT EXISTS ( \
                 SELECT 1 FROM users u \
                 WHERE u.id = s.user_id AND s.created_at < u.sessions_invalidated_at) \
         RETURNING s.expires_at",
    )
    .bind(hashed_token)
    .bind(lifetime.idle_days)
    .bind(lifetime.extend_throttle_hours)
    .bind(lifetime.max_age_days)
    .fetch_optional(pool)
    .await?;
    Ok(new_expiry)
}

#[cfg(test)]
mod session_lifetime_tests {
    use chrono::{Duration, TimeZone, Utc};

    use super::*;

    const LIFETIME: SessionLifetime = SessionLifetime {
        idle_days: 14,
        extend_throttle_hours: 24,
        max_age_days: 90,
    };

    #[test]
    fn the_defaults_are_accepted() {
        assert_eq!(
            SessionLifetime::try_new(14, 24, 90).expect("valid"),
            LIFETIME
        );
        assert_eq!(LIFETIME.cookie_max_age_secs(), 7_776_000);
    }

    #[test]
    fn an_unworkable_policy_is_refused_at_startup() {
        for (idle, throttle, cap) in [
            (0, 0, 90),
            (14, 24, 13),
            (14, 14 * 24, 90),
            (14, -1, 90),
            (i64::from(i32::MAX) + 1, 24, i64::from(i32::MAX) + 1),
        ] {
            assert!(
                SessionLifetime::try_new(idle, throttle, cap).is_err(),
                "{idle}/{throttle}/{cap} must be refused"
            );
        }
    }

    #[test]
    fn a_session_is_due_once_its_expiry_last_moved_more_than_the_throttle_ago() {
        let signed_in = Utc.with_ymd_and_hms(2026, 11, 1, 12, 0, 0).unwrap();
        let expires = signed_in + Duration::days(14);
        // Moved 23h ago: not due; 25h ago: due.
        assert!(!LIFETIME.extension_due(signed_in, expires, signed_in + Duration::hours(23)));
        assert!(LIFETIME.extension_due(signed_in, expires, signed_in + Duration::hours(25)));
    }

    #[test]
    fn an_expired_session_is_never_due() {
        let signed_in = Utc.with_ymd_and_hms(2026, 11, 1, 12, 0, 0).unwrap();
        let expires = signed_in + Duration::days(14);
        assert!(!LIFETIME.extension_due(signed_in, expires, expires));
        assert!(!LIFETIME.extension_due(signed_in, expires, expires + Duration::days(1)));
    }

    #[test]
    fn a_session_at_its_absolute_cap_is_never_due() {
        let signed_in = Utc.with_ymd_and_hms(2026, 8, 1, 12, 0, 0).unwrap();
        let cap = signed_in + Duration::days(90);
        let now = cap - Duration::days(5);
        assert!(!LIFETIME.extension_due(signed_in, cap, now));
        // Just short of the cap it is due, once, to reach the cap.
        assert!(LIFETIME.extension_due(signed_in, cap - Duration::hours(1), now));
    }
}

/// The "log out everywhere" action (M14/L6, 2026-09-26 Repeater Signal
/// review): ends every session this user currently holds -- including,
/// implicitly, the very session making this call -- and immediately
/// reissues a brand-new one for the caller's own current browser, so the
/// visitor triggering this from their account menu isn't logged out of
/// their own request along with everything else.
///
/// Three things happen in one transaction, so a failure partway through
/// can't leave the user in a half-revoked state (marker set but old
/// sessions still live, or old sessions gone but no marker and no new
/// session to replace them):
///
/// 1. `users.sessions_invalidated_at` is set to `NOW()` -- the marker
///    `get_session_with_user` checks on every future authenticated
///    request, kept as defense in depth for any future revocation path
///    that sets it WITHOUT itself deleting rows (e.g. a hypothetical
///    admin action or IdP-webhook-driven revocation, neither of which
///    this fix implements -- see this finding's own scope note).
/// 2. Every existing `sessions` row for this user is deleted outright,
///    rather than left to expire naturally or to be caught by the marker
///    check above on their next request -- what actually makes "log out
///    everywhere" immediate rather than eventually-consistent.
/// 3. A fresh session is inserted for the SAME user, so the caller's own
///    browser can carry on logged in under a new token. Its `created_at`
///    comes from the same transaction's `NOW()` as the marker written in
///    step 1 -- see `get_session_with_user`'s own doc comment for why
///    that function's comparison is `>=`, not `>`, specifically so this
///    reissued session isn't rejected by the very marker this call just
///    set.
///
/// Returns the new session's plaintext token (never stored -- see
/// `crate::auth::hash_session_token`), which the caller sets as the new
/// `distant_signal_session` cookie, and how many rows were deleted.
pub async fn invalidate_all_sessions_and_reissue(
    pool: &PgPool,
    user_id: &str,
    lifetime: SessionLifetime,
    login_at: chrono::DateTime<chrono::Utc>,
    authenticated_at: Option<chrono::DateTime<chrono::Utc>>,
    options: RevokeOthersOptions,
) -> Result<ReissuedSession> {
    let mut tx = pool.begin().await?;
    // The marker is the caller's login time, not `NOW()`: the reissued
    // session carries that time as its `created_at` (below), and
    // `get_session_with_user` only accepts a session created at or after the
    // marker. Every other session is deleted in this transaction, so
    // nothing older than the marker survives.
    sqlx::query("UPDATE users SET sessions_invalidated_at = LEAST(NOW(), $2) WHERE id = $1")
        .bind(user_id)
        .bind(login_at)
        .execute(&mut *tx)
        .await?;
    let sessions_deleted = sqlx::query("DELETE FROM sessions WHERE user_id = $1")
        .bind(user_id)
        .execute(&mut *tx)
        .await?
        .rows_affected();
    // Delegated tokens are refused when issued before the later of the
    // grant's `not_before` and `sessions_invalidated_at`
    // (`auth::delegated`). The marker above is the caller's login time, no
    // longer NOW(), so it would let a token issued since that login live
    // on: move each live grant's `not_before` to now to keep "tokens issued
    // before this are refused".
    sqlx::query(
        "UPDATE delegated_grants SET not_before = NOW() \
         WHERE user_id = $1 AND revoked_at IS NULL",
    )
    .bind(user_id)
    .execute(&mut *tx)
    .await?;
    if options.calendar_feed {
        sqlx::query(
            "UPDATE unlisted_links SET revoked_at = NOW() \
             WHERE resource_type = $1 AND resource_id = $2 AND revoked_at IS NULL",
        )
        .bind(crate::data::calendar_feed::RESOURCE_TYPE)
        .bind(user_id)
        .execute(&mut *tx)
        .await?;
    }
    if options.share_links {
        // The journey share links the user created, named by type: the
        // table is polymorphic, so a future resource type must not be
        // swept up here (the calendar feed has its own flag). The same
        // `revoked_at = NOW()` as `unlisted_links::revoke_journey_link`.
        sqlx::query(
            "UPDATE unlisted_links SET revoked_at = NOW() \
             WHERE created_by = $1 AND resource_type = 'journey' AND revoked_at IS NULL",
        )
        .bind(user_id)
        .execute(&mut *tx)
        .await?;
    }
    if options.invite_links {
        sqlx::query(
            "UPDATE group_invite_links SET revoked_at = NOW() \
             WHERE created_by = $1 AND revoked_at IS NULL",
        )
        .bind(user_id)
        .execute(&mut *tx)
        .await?;
    }
    if options.personal_tokens {
        crate::data::personal_tokens::revoke_all_for_user(
            &mut *tx,
            user_id,
            crate::data::personal_tokens::RevokeReason::User,
        )
        .await?;
    }
    let token = crate::auth::generate_session_token();
    // `created_at` and `authenticated_at` are the caller's own, not now:
    // reissuing must not make an old session look fresh, or pass for a recent
    // login ([`login_is_recent`]). The expiry stays inside the absolute cap
    // counted from that login.
    sqlx::query(
        "INSERT INTO sessions \
             (id, user_id, refresh_token, created_at, expires_at, authenticated_at) \
         VALUES ($1, $2, NULL, LEAST(NOW(), $3), \
                 LEAST(NOW() + make_interval(days => $4), \
                       LEAST(NOW(), $3) + make_interval(days => $5)), $6)",
    )
    .bind(crate::auth::hash_session_token(&token))
    .bind(user_id)
    .bind(login_at)
    .bind(lifetime.idle_days)
    .bind(lifetime.max_age_days)
    .bind(authenticated_at)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(ReissuedSession {
        token,
        sessions_deleted,
    })
}

/// What [`invalidate_all_sessions_and_reissue`] did: the new session's
/// plaintext token (the cookie value) and the number of sessions it ended.
/// Deliberately no `Debug`: the token is a credential.
pub struct ReissuedSession {
    pub token: String,
    pub sessions_deleted: u64,
}

/// What else "log out other sessions" ends besides the sessions. Each is
/// off by default: a feed link and a personal token exist to keep a
/// calendar app or a device working across the user's own logouts, so they
/// are revoked only when the request asks (`revokeCalendarFeed`,
/// `revokePersonalTokens`), and so are the share and invite links the user
/// created (`revokeShareLinks`, `revokeInviteLinks`).
#[expect(
    clippy::struct_excessive_bools,
    reason = "independent opt-in flags, one per kind of credential or link"
)]
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct RevokeOthersOptions {
    /// Revoke the calendar feed link (docs/calendar-feed.md).
    pub calendar_feed: bool,
    /// Revoke every personal API token (docs/personal-api-tokens.md).
    pub personal_tokens: bool,
    /// Revoke the journey share links the user created (`revokeShareLinks`).
    pub share_links: bool,
    /// Revoke the group invite links the user created (`revokeInviteLinks`).
    pub invite_links: bool,
}

/// Whether a session counts as a recent login at `now`: its user last
/// authenticated at the login service (`sessions.authenticated_at`) inside
/// the window, in minutes (`SESSION_RECENT_LOGIN_MINUTES`). `None`, not
/// known, never does. A time in the future (clock skew) does.
#[must_use]
pub fn login_is_recent(
    authenticated_at: Option<chrono::DateTime<chrono::Utc>>,
    now: chrono::DateTime<chrono::Utc>,
    window_minutes: i64,
) -> bool {
    authenticated_at.is_some_and(|at| now - at <= chrono::Duration::minutes(window_minutes))
}

/// Ends every session `user_id` holds, with no replacement: the server-side
/// revocation behind the admin action (`routes::admin`) and OIDC back-channel
/// logout (`routes::auth::backchannel_logout`), where the caller is not the
/// user whose sessions end.
///
/// Same two steps as [`invalidate_all_sessions_and_reissue`], in one
/// transaction: set `sessions_invalidated_at = NOW()` (so a session row
/// that somehow survives, e.g. one inserted by a login that committed
/// concurrently with an older snapshot, is still rejected by
/// [`get_session_with_user`]) and delete the rows outright.
///
/// Both callers also end the user's delegated-access grants, in the same
/// transaction (spec 2026-10-14 §5.9: an admin revoke and an Authentik
/// logout revoke the grant, D-7), with `grant_reason` recorded on each.
///
/// Returns `Ok(None)` when no user has this id (nothing to revoke), else how
/// many session rows were deleted and grants revoked.
pub async fn revoke_all_sessions(
    pool: &PgPool,
    user_id: &str,
    grant_reason: crate::data::delegated::RevokeReason,
) -> Result<Option<SessionRevocation>> {
    let mut tx = pool.begin().await?;
    let found: Option<String> = sqlx::query_scalar(
        "UPDATE users SET sessions_invalidated_at = NOW() WHERE id = $1 RETURNING id",
    )
    .bind(user_id)
    .fetch_optional(&mut *tx)
    .await?;
    if found.is_none() {
        tx.rollback().await?;
        return Ok(None);
    }
    let sessions_deleted = sqlx::query("DELETE FROM sessions WHERE user_id = $1")
        .bind(user_id)
        .execute(&mut *tx)
        .await?
        .rows_affected();
    let grants_revoked =
        crate::data::delegated::revoke_grants_for_user(&mut *tx, user_id, None, grant_reason)
            .await?;
    // An administrator's revocation also ends the user's personal API
    // tokens. A back-channel logout does not: a token exists to keep a
    // device working across the user's own logouts
    // (docs/specs/personal-api-tokens.md §8.3).
    let tokens_revoked = if grant_reason == crate::data::delegated::RevokeReason::Admin {
        crate::data::personal_tokens::revoke_all_for_user(
            &mut *tx,
            user_id,
            crate::data::personal_tokens::RevokeReason::Admin,
        )
        .await?
    } else {
        0
    };
    tx.commit().await?;
    Ok(Some(SessionRevocation {
        sessions_deleted,
        grants_revoked,
        tokens_revoked,
    }))
}

/// Ends every session `user_id` holds, the caller's own included, for "log
/// out everywhere" (`routes::auth::logout_everywhere`). Returns how many
/// session rows it deleted (0 is fine: a second call, or the back-channel
/// logout the identity provider sends next, finds none).
///
/// One transaction: set `sessions_invalidated_at = NOW()`, delete the rows,
/// and move each live delegated grant's `not_before` to now, so delegated
/// tokens issued before this are refused (the same as "log out other
/// sessions", [`invalidate_all_sessions_and_reissue`]). The grants are NOT
/// revoked here: the identity provider's back-channel logout that follows
/// the redirect to its end-session URL revokes them
/// ([`revoke_all_sessions`], reason `backchannel`), and until then a
/// connected app only needs to be refused its older tokens. The grant's
/// `revoked_reason` stays a value the schema already knows.
///
/// `revoke_personal_tokens` also revokes every personal API token, in the
/// same transaction; without it they keep working.
pub async fn end_all_sessions(
    pool: &PgPool,
    user_id: &str,
    revoke_personal_tokens: bool,
) -> Result<SessionRevocation> {
    let mut tx = pool.begin().await?;
    sqlx::query("UPDATE users SET sessions_invalidated_at = NOW() WHERE id = $1")
        .bind(user_id)
        .execute(&mut *tx)
        .await?;
    let sessions_deleted = sqlx::query("DELETE FROM sessions WHERE user_id = $1")
        .bind(user_id)
        .execute(&mut *tx)
        .await?
        .rows_affected();
    sqlx::query(
        "UPDATE delegated_grants SET not_before = NOW() \
         WHERE user_id = $1 AND revoked_at IS NULL",
    )
    .bind(user_id)
    .execute(&mut *tx)
    .await?;
    let tokens_revoked = if revoke_personal_tokens {
        crate::data::personal_tokens::revoke_all_for_user(
            &mut *tx,
            user_id,
            crate::data::personal_tokens::RevokeReason::User,
        )
        .await?
    } else {
        0
    };
    tx.commit().await?;
    Ok(SessionRevocation {
        sessions_deleted,
        grants_revoked: 0,
        tokens_revoked,
    })
}

/// What [`revoke_all_sessions`] or [`end_all_sessions`] ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SessionRevocation {
    pub sessions_deleted: u64,
    pub grants_revoked: u64,
    /// Personal API tokens revoked: by an admin's revocation, or by "log out
    /// everywhere" when the user asked for it.
    pub tokens_revoked: u64,
}

/// The ids of every user whose stored username (the `preferred_username`
/// claim, as of their last sign-in) matches `username`, case-insensitively.
/// Lets an admin name a user by their Authentik username rather than by the
/// opaque OIDC subject. More than one match is possible (`users.username` is
/// not unique here: it is a snapshot, and an `IdP` username can be renamed and
/// reused), which the caller must treat as ambiguous rather than pick one.
/// Capped at 2 rows: the caller only needs to know "none, one, or several".
/// A sequential scan of `users` is fine at this app's size and for a rare
/// admin action.
pub async fn find_user_ids_by_username(pool: &PgPool, username: &str) -> Result<Vec<String>> {
    let ids = sqlx::query_scalar(
        "SELECT id FROM users WHERE lower(username) = lower($1) ORDER BY id LIMIT 2",
    )
    .bind(username.trim())
    .fetch_all(pool)
    .await?;
    Ok(ids)
}

/// How many sessions `user_id` holds right now (live or not yet swept).
pub async fn count_sessions(pool: &PgPool, user_id: &str) -> Result<u64> {
    let count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM sessions WHERE user_id = $1")
        .bind(user_id)
        .fetch_one(pool)
        .await?;
    Ok(u64::try_from(count).unwrap_or(0))
}

/// Deletes one session by its hashed token. Returns the owner of the row it
/// deleted, `None` when there was no such row (an idempotent logout).
pub async fn delete_session(pool: &PgPool, hashed_token: &str) -> Result<Option<String>> {
    let owner = sqlx::query_scalar("DELETE FROM sessions WHERE id = $1 RETURNING user_id")
        .bind(hashed_token)
        .fetch_optional(pool)
        .await?;
    Ok(owner)
}

/// Deletes every `sessions` row whose `expires_at` has already passed.
/// `get_session_with_user` already excludes an expired row from every
/// lookup (`WHERE s.expires_at > NOW()`), so a row this deletes was never
/// usable as a live session anyway -- this exists purely so the table
/// doesn't grow without bound on a long-lived deployment, backed by the
/// `sessions_expires_at` index (`migrations/20260925220000_sessions_expires_at_index.sql`)
/// so the sweep that calls this stays a cheap, index-only-ish DELETE
/// rather than a full scan as the table grows. Called periodically by
/// `main.rs`'s `session_cleanup_sweep_loop`, mirroring the "a
/// request/response server also runs one background interval loop"
/// pattern already established there for the schedule-match/
/// reconciliation/backlog-match sweeps.
///
/// Returns the number of rows deleted (for logging only -- callers should
/// never branch on this).
pub async fn prune_expired_sessions(pool: &PgPool) -> Result<u64> {
    let result = sqlx::query("DELETE FROM sessions WHERE expires_at <= NOW()")
        .execute(pool)
        .await?;
    crate::session_events::record_swept(result.rows_affected());
    Ok(result.rows_affected())
}

/// Deliberately derives NEITHER `Debug` nor `Clone`, unlike the other row
/// types in this module. All three fields are plaintext single-use
/// secrets, and a derived `Debug` is exactly how they end up in a log line
/// or a panic message -- the same reasoning that made `AppState`'s and
/// `OidcConfig`'s `Debug` impls hand-rolled and secret-redacting (see
/// `crate::app` and `crate::auth::oidc`); there is nothing worth printing
/// here at all, so this one simply goes without. Nothing debug-formats or
/// clones one today, and leaving the derives in place is just an open
/// invitation for a future `tracing::debug!(?stored)` to change that.
///
/// # Why these three columns are stored plaintext, unlike `sessions.id`
///
/// `sessions.id` stores a SHA-256 digest of the session cookie value (see
/// `crate::auth::hash_session_token`'s own doc comment), specifically so a
/// DB dump/leak alone can't be replayed as a live session. `pkce_verifier`,
/// `nonce`, and `csrf_state` were reviewed against that same bar (2026-09-25
/// Low-severity auth-core review) and deliberately left plaintext, for two
/// independent reasons that don't both apply the same way to every column
/// here:
///
/// 1. `pkce_verifier` and `nonce` are not compared for equality by this
///    app at all -- `pkce_verifier` is sent VERBATIM to the `IdP`'s token
///    endpoint in the code exchange (`app.oidc.exchange_code`, PKCE's own
///    RFC 7636 mechanism requires the raw `code_verifier`, not a digest of
///    it), and `nonce` is handed to `openidconnect`'s own ID-token verifier
///    to compare against the `nonce` claim inside the returned ID token.
///    Both round-trip through this app as opaque values it must hand back
///    UNCHANGED; a one-way hash, by construction, cannot be reversed back
///    into the value either of those consumers need. Storing anything other
///    than the plaintext here would break the OIDC flow itself, not just
///    add friction -- so, unlike `sessions.id`, there is no hash-and-compare
///    substitute available for these two columns at all.
/// 2. `csrf_state` genuinely COULD be hashed the same way `sessions.id` is
///    (`routes::auth::callback` only ever compares it for equality against
///    the `state` query parameter Authentik echoes back, never sends it
///    anywhere or reads it back out; a forced login's also carries a hash of
///    its account, `oidc::state_for_account`). It is left plaintext anyway because
///    the blast radius a leaked row actually carries is much smaller than a
///    leaked session: reading this table at all already requires the same
///    direct DB access a leaked `sessions` row would require, and once an
///    attacker has that, `oidc_login_state` rows are single-use (`DELETE
///    ... RETURNING` on first consumption, see `consume_login_state`) and
///    expire after 15 minutes (`insert_login_state`'s own sweep, and
///    `consume_login_state`'s own `WHERE created_at > NOW() - INTERVAL '15
///    minutes'`) -- vs. a `sessions` row, which stays valid and replayable
///    for up to `session_ttl_days` (14 days by default). Full parity with
///    `sessions.id` would cost a second hashing/lookup path (`callback`
///    would need to hash the incoming `state` param before comparing) for a
///    window of exposure roughly 1300x shorter than the value that
///    parity-driven design already protects. Judged not worth it here; kept
///    plaintext alongside `pkce_verifier`/`nonce` instead of introducing an
///    inconsistent "two columns hashed, two not" shape in the same table.
#[derive(sqlx::FromRow)]
pub struct LoginState {
    pub pkce_verifier: String,
    pub nonce: String,
    pub csrf_state: String,
    pub return_to: Option<String>,
}

/// See `oidc_login_state_created_at`
/// (`crates/ds-store/migrations/20260925221000_oidc_login_state_created_at_index.sql`)
/// for why the sweep DELETE below is indexed -- without it, this function
/// (called on EVERY hit to `GET /auth/login`, not on a periodic timer the
/// way `sessions`' equivalent `prune_expired_sessions` is) would run a
/// sequential scan of the whole table on every single request to a public,
/// unauthenticated, credential-free endpoint.
pub async fn insert_login_state(
    pool: &PgPool,
    id: &str,
    pkce_verifier: &str,
    nonce: &str,
    csrf_state: &str,
    return_to: Option<&str>,
) -> Result<()> {
    // Opportunistic cleanup -- no cron needed for a table this small and
    // self-limiting; every login attempt takes out its own trash.
    sqlx::query("DELETE FROM oidc_login_state WHERE created_at < NOW() - INTERVAL '15 minutes'")
        .execute(pool)
        .await?;
    sqlx::query(
        "INSERT INTO oidc_login_state (id, pkce_verifier, nonce, csrf_state, return_to, created_at) \
         VALUES ($1, $2, $3, $4, $5, NOW())",
    )
    .bind(id)
    .bind(pkce_verifier)
    .bind(nonce)
    .bind(csrf_state)
    .bind(return_to)
    .execute(pool)
    .await?;
    Ok(())
}

/// Read-only counterpart to `consume_login_state` below -- does NOT delete
/// the row. `routes::auth::callback` (2026-09-26 Repeater Signal review,
/// L3) calls this FIRST and only calls `consume_login_state` to actually
/// delete the row after successfully comparing `csrf_state` against the
/// incoming request's own `state` parameter. Before that reordering, the
/// row was deleted unconditionally before the comparison ever ran, so a
/// cross-site top-level GET to `/auth/callback` carrying the victim's own
/// `login_state_id` cookie (Lax cookies still ride along on a top-level
/// GET) and ANY `state` value burned the victim's real, in-flight login
/// attempt for free -- the attacker's request didn't need to guess the
/// correct `state` at all, just to arrive before the victim's own
/// callback did. Leaving the row in place on a mismatch means a
/// mismatched/attacker-triggered request costs the victim nothing: their
/// own subsequent legitimate callback still finds its login state intact.
/// `None` under the exact same conditions `consume_login_state` returns
/// `None` for: unknown id, or older than the 15-minute window
/// `insert_login_state` also sweeps on.
pub async fn peek_login_state(pool: &PgPool, id: &str) -> Result<Option<LoginState>> {
    let row = sqlx::query_as::<_, LoginState>(
        "SELECT pkce_verifier, nonce, csrf_state, return_to FROM oidc_login_state \
         WHERE id = $1 AND created_at > NOW() - INTERVAL '15 minutes'",
    )
    .bind(id)
    .fetch_optional(pool)
    .await?;
    Ok(row)
}

/// Fetches and deletes in one step -- login state is single-use by
/// construction (a replayed callback with the same state must not
/// succeed twice). `None` if the id is unknown, already consumed, or
/// older than the 15-minute window `insert_login_state` also sweeps on.
///
/// Callers should call `peek_login_state` first and only reach for this
/// once the comparison against the incoming `state` parameter has already
/// succeeded -- see that function's own doc comment (L3) for why deleting
/// unconditionally, before that comparison, is itself the bug.
pub async fn consume_login_state(pool: &PgPool, id: &str) -> Result<Option<LoginState>> {
    let row = sqlx::query_as::<_, LoginState>(
        "DELETE FROM oidc_login_state \
         WHERE id = $1 AND created_at > NOW() - INTERVAL '15 minutes' \
         RETURNING pkce_verifier, nonce, csrf_state, return_to",
    )
    .bind(id)
    .fetch_optional(pool)
    .await?;
    Ok(row)
}

/// L3 (2026-09-26 Repeater Signal review): `peek_login_state` must never
/// burn the row, so a mismatched/attacker-triggered callback (which only
/// ever reaches the peek, never the consume -- see `routes::auth::callback`)
/// leaves the victim's in-flight login attempt intact, while
/// `consume_login_state` keeps its single-use guarantee.
#[cfg(test)]
mod login_state_db_tests {
    use super::*;

    #[tokio::test]
    #[ignore = "requires a live database; see the plan's Global Constraints for the \
                DATABASE_URL incantation, then run with `cargo test -p api \
                peeking_login_state_never_consumes_it_but_consuming_is_still_single_use -- \
                --ignored --test-threads=1`"]
    async fn peeking_login_state_never_consumes_it_but_consuming_is_still_single_use() {
        use sqlx::postgres::PgPoolOptions;

        let database_url =
            std::env::var("DATABASE_URL").expect("DATABASE_URL must be set to run this test");
        let pool = PgPoolOptions::new()
            .connect(&database_url)
            .await
            .expect("connect to postgres");

        let id = "test-login-state-peek-then-consume";
        insert_login_state(&pool, id, "verifier", "nonce", "real-csrf-state", None)
            .await
            .expect("insert login state");

        // Stands in for a cross-site callback carrying the victim's cookie
        // and a WRONG `state`: `callback` peeks, sees the mismatch, and
        // returns without consuming. Repeat it to prove it's truly
        // non-destructive, not just "survives once".
        for _ in 0..3 {
            let peeked = peek_login_state(&pool, id)
                .await
                .expect("peek login state")
                .expect("login state must still be there after a peek");
            assert_ne!(peeked.csrf_state, "attacker-guessed-state");
        }

        // The victim's own legitimate callback then consumes it...
        let consumed = consume_login_state(&pool, id)
            .await
            .expect("consume login state")
            .expect("the victim's real login state must survive the attacker's attempts");
        assert_eq!(consumed.csrf_state, "real-csrf-state");

        // ...exactly once: a replay finds nothing, via either path.
        assert!(
            consume_login_state(&pool, id)
                .await
                .expect("second consume")
                .is_none(),
            "login state must remain single-use"
        );
        assert!(
            peek_login_state(&pool, id)
                .await
                .expect("peek after consume")
                .is_none()
        );
    }
}

#[cfg(test)]
mod db_tests {
    use super::*;

    async fn name_test_pool(ids: &[&str]) -> PgPool {
        let database_url =
            std::env::var("DATABASE_URL").expect("DATABASE_URL must be set to run this test");
        let pool = sqlx::postgres::PgPoolOptions::new()
            .connect(&database_url)
            .await
            .expect("connect to postgres");
        clear_name_test_users(&pool, ids).await;
        pool
    }

    async fn clear_name_test_users(pool: &PgPool, ids: &[&str]) {
        sqlx::query("DELETE FROM users WHERE id = ANY($1)")
            .bind(ids)
            .execute(pool)
            .await
            .expect("clear fixture users");
    }

    fn named(sub: &str, name: Option<&str>, username: Option<&str>) -> OidcIdentity {
        OidcIdentity {
            sub: sub.to_string(),
            name: name.map(str::to_string),
            preferred_username: username.map(str::to_string),
            groups: Vec::new(),
        }
    }

    async fn stored_names(pool: &PgPool, id: &str) -> (Option<String>, Option<String>) {
        sqlx::query_as("SELECT name, username FROM users WHERE id = $1")
            .bind(id)
            .fetch_one(pool)
            .await
            .expect("read the stored names")
    }

    /// Everything a `tracing` subscriber writes, for asserting on log lines.
    #[derive(Clone, Default)]
    struct CapturedLogs(std::sync::Arc<std::sync::Mutex<Vec<u8>>>);

    impl CapturedLogs {
        fn text(&self) -> String {
            String::from_utf8(self.0.lock().unwrap().clone()).expect("utf-8 logs")
        }
    }

    impl std::io::Write for CapturedLogs {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(buf);
            Ok(buf.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for CapturedLogs {
        type Writer = CapturedLogs;
        fn make_writer(&'a self) -> Self::Writer {
            self.clone()
        }
    }

    /// Account continuity is removed: a login is keyed on its `sub` alone,
    /// never re-keys an existing account, and neither reads nor writes
    /// `users.discord_id`. The column still exists until the ds-core
    /// migration that drops it, so this checks it stays NULL when it is
    /// there, and passes unchanged once it is gone.
    #[tokio::test]
    #[ignore = "requires a live database; run with `cargo test -p api \
                a_login_is_keyed_on_sub_alone_and_leaves_discord_id_null -- --ignored`"]
    async fn a_login_is_keyed_on_sub_alone_and_leaves_discord_id_null() {
        const OLD: &str = "TEST-USER-NO-REKEY-OLD";
        const NEW: &str = "TEST-USER-NO-REKEY-NEW";
        let pool = name_test_pool(&[OLD, NEW]).await;
        let old = upsert_user(&pool, &named(OLD, Some("Old Rider"), Some("old-rider")))
            .await
            .expect("first login");
        assert!(old.created);

        let new = upsert_user(&pool, &named(NEW, Some("Old Rider"), Some("old-rider")))
            .await
            .expect("login under a new sub");
        assert!(new.created, "a new sub is a new account, not a re-key");
        assert_eq!(new.id, NEW);
        let again = upsert_user(&pool, &named(OLD, Some("Old Rider"), Some("old-rider")))
            .await
            .expect("the old sub logs in again");
        assert!(!again.created);
        let ids: Vec<String> =
            sqlx::query_scalar("SELECT id FROM users WHERE id = ANY($1) ORDER BY id")
                .bind(vec![OLD, NEW])
                .fetch_all(&pool)
                .await
                .expect("read the accounts");
        assert_eq!(ids, vec![NEW.to_string(), OLD.to_string()]);

        let has_column: bool = sqlx::query_scalar(
            "SELECT EXISTS (SELECT 1 FROM information_schema.columns \
             WHERE table_schema = 'public' AND table_name = 'users' \
               AND column_name = 'discord_id')",
        )
        .fetch_one(&pool)
        .await
        .expect("look for the column");
        if has_column {
            let set: i64 = sqlx::query_scalar(
                "SELECT COUNT(*) FROM users WHERE id = ANY($1) AND discord_id IS NOT NULL",
            )
            .bind(vec![OLD, NEW])
            .fetch_one(&pool)
            .await
            .expect("count stored Discord ids");
            assert_eq!(set, 0, "login must leave users.discord_id NULL");
        }
        clear_name_test_users(&pool, &[OLD, NEW]).await;
    }

    /// 2026-11-06: `ds-sso` briefly sent no name claims, and every login
    /// set the user's name and username to NULL. A login without them now
    /// keeps both, logs a WARN naming only the user id, and counts
    /// `distant_signal_api_login_missing_name_claims_total`. A login with
    /// one of the two keeps the missing one and is not counted.
    #[tokio::test]
    #[ignore = "requires a live database; run with `cargo test -p api \
                a_login_without_name_claims_keeps_the_stored_names -- --ignored`"]
    async fn a_login_without_name_claims_keeps_the_stored_names() {
        const ID: &str = "TEST-USER-NAMES-KEPT";
        let pool = name_test_pool(&[ID]).await;
        upsert_user(&pool, &named(ID, Some("Kept Rider"), Some("kept-rider")))
            .await
            .expect("first login");

        let logs = CapturedLogs::default();
        let subscriber = tracing_subscriber::fmt()
            .with_max_level(tracing::Level::TRACE)
            .with_writer(logs.clone())
            .with_ansi(false)
            .finish();
        let _log_guard = tracing::subscriber::set_default(subscriber);
        let recorder = metrics_exporter_prometheus::PrometheusBuilder::new().build_recorder();
        let handle = recorder.handle();
        let _metrics_guard = metrics::set_default_local_recorder(&recorder);

        let user = upsert_user(&pool, &named(ID, None, None))
            .await
            .expect("claimless login");
        assert!(!user.created);
        assert_eq!(user.name.as_deref(), Some("Kept Rider"));
        assert_eq!(user.username.as_deref(), Some("kept-rider"));
        assert_eq!(
            stored_names(&pool, ID).await,
            (
                Some("Kept Rider".to_string()),
                Some("kept-rider".to_string())
            )
        );
        // Blank claims are the same as none.
        let user = upsert_user(&pool, &named(ID, Some(" "), Some("")))
            .await
            .expect("blank-claims login");
        assert_eq!(user.name.as_deref(), Some("Kept Rider"));
        assert_eq!(user.username.as_deref(), Some("kept-rider"));

        let rendered = handle.render();
        assert!(
            rendered.contains("distant_signal_api_login_missing_name_claims_total 2"),
            "{rendered}"
        );
        let text = logs.text();
        assert!(text.contains("WARN"), "{text}");
        assert!(text.contains(ID), "{text}");
        assert!(!text.contains("Kept Rider"), "{text}");
        assert!(!text.contains("kept-rider"), "{text}");

        // One claim present: it is stored, the missing one is kept, and
        // nothing is counted.
        let user = upsert_user(&pool, &named(ID, None, Some("renamed-rider")))
            .await
            .expect("username-only login");
        assert_eq!(user.name.as_deref(), Some("Kept Rider"));
        assert_eq!(user.username.as_deref(), Some("renamed-rider"));
        let user = upsert_user(&pool, &named(ID, Some("Renamed Rider"), None))
            .await
            .expect("name-only login");
        assert_eq!(user.name.as_deref(), Some("Renamed Rider"));
        assert_eq!(user.username.as_deref(), Some("renamed-rider"));
        let rendered = handle.render();
        assert!(
            rendered.contains("distant_signal_api_login_missing_name_claims_total 2"),
            "{rendered}"
        );

        clear_name_test_users(&pool, &[ID]).await;
    }

    /// Present claims still overwrite: a rename at the `IdP` reaches DS at
    /// the next login.
    #[tokio::test]
    #[ignore = "requires a live database; run with `cargo test -p api \
                a_login_with_new_names_overwrites_the_stored_ones -- --ignored`"]
    async fn a_login_with_new_names_overwrites_the_stored_ones() {
        const ID: &str = "TEST-USER-NAMES-RENAMED";
        let pool = name_test_pool(&[ID]).await;
        upsert_user(&pool, &named(ID, Some("Old Rider"), Some("old-rider")))
            .await
            .expect("first login");
        let user = upsert_user(&pool, &named(ID, Some("New Rider"), Some("new-rider")))
            .await
            .expect("renamed login");
        assert_eq!(user.name.as_deref(), Some("New Rider"));
        assert_eq!(user.username.as_deref(), Some("new-rider"));
        assert_eq!(
            stored_names(&pool, ID).await,
            (Some("New Rider".to_string()), Some("new-rider".to_string()))
        );
        clear_name_test_users(&pool, &[ID]).await;
    }

    /// A first login without name claims (absent or blank) creates the
    /// user with NULLs, never `''`, and is counted like any other.
    #[tokio::test]
    #[ignore = "requires a live database; run with `cargo test -p api \
                a_first_login_without_name_claims_stores_null -- --ignored`"]
    async fn a_first_login_without_name_claims_stores_null() {
        const ABSENT: &str = "TEST-USER-NAMES-NEW-ABSENT";
        const BLANK: &str = "TEST-USER-NAMES-NEW-BLANK";
        let pool = name_test_pool(&[ABSENT, BLANK]).await;
        let recorder = metrics_exporter_prometheus::PrometheusBuilder::new().build_recorder();
        let handle = recorder.handle();
        let _metrics_guard = metrics::set_default_local_recorder(&recorder);

        for (id, identity) in [
            (ABSENT, named(ABSENT, None, None)),
            (BLANK, named(BLANK, Some("   "), Some(""))),
        ] {
            let user = upsert_user(&pool, &identity).await.expect("first login");
            assert!(user.created, "{id}");
            assert_eq!((user.name, user.username), (None, None), "{id}");
            assert_eq!(stored_names(&pool, id).await, (None, None), "{id}");
        }
        let rendered = handle.render();
        assert!(
            rendered.contains("distant_signal_api_login_missing_name_claims_total 2"),
            "{rendered}"
        );
        clear_name_test_users(&pool, &[ABSENT, BLANK]).await;
    }

    #[tokio::test]
    #[ignore = "requires a live database; see the plan's Global Constraints for the \
                DATABASE_URL incantation, then run with `cargo test -p api \
                session_round_trip_creates_looks_up_and_deletes -- --ignored --test-threads=1`"]
    async fn session_round_trip_creates_looks_up_and_deletes() {
        use sqlx::postgres::PgPoolOptions;

        let database_url =
            std::env::var("DATABASE_URL").expect("DATABASE_URL must be set to run this test");
        let pool = PgPoolOptions::new()
            .connect(&database_url)
            .await
            .expect("connect to postgres");

        let mut identity = OidcIdentity {
            sub: "TEST-USER-ROUND-TRIP".to_string(),
            name: Some("Test Rider".to_string()),
            preferred_username: Some("test-rider".to_string()),
            groups: Vec::new(),
        };
        sqlx::query("DELETE FROM users WHERE id = $1")
            .bind(&identity.sub)
            .execute(&pool)
            .await
            .expect("clear a leftover fixture row");
        let user = upsert_user(&pool, &identity).await.expect("upsert user");
        assert_eq!(user.id, "TEST-USER-ROUND-TRIP");
        assert_eq!(user.name.as_deref(), Some("Test Rider"));
        assert_eq!(user.username.as_deref(), Some("test-rider"));
        assert!(user.created, "the first sign-in creates the row");

        // A return visit is not a new user.
        let user = upsert_user(&pool, &identity).await.expect("re-upsert user");
        assert!(!user.created, "a return visit updates the existing row");

        // A blank `name` claim -- what an IdP with no name on file for the
        // user actually sends -- is never stored as `''` (which made
        // `display_label`'s fallback, and the frontend's own placeholder,
        // fail to fire). On a returning user it counts as no claim, so the
        // stored name stays; a new user gets NULL
        // (`a_first_login_without_name_claims_stores_null`). The padding
        // around an otherwise-real value is trimmed.
        identity.name = Some("   ".to_string());
        identity.preferred_username = Some("  test-rider  ".to_string());
        let user = upsert_user(&pool, &identity).await.expect("re-upsert user");
        assert_eq!(user.name.as_deref(), Some("Test Rider"));
        assert_eq!(user.username.as_deref(), Some("test-rider"));

        identity.preferred_username = Some(String::new());
        let user = upsert_user(&pool, &identity).await.expect("re-upsert user");
        assert_eq!(user.username.as_deref(), Some("test-rider"));

        identity.name = Some("Test Rider".to_string());

        insert_session(&pool, "test-hashed-token", &user.id, 14)
            .await
            .expect("insert session");

        let found = get_session_with_user(&pool, "test-hashed-token")
            .await
            .expect("lookup session")
            .expect("session should exist");
        assert_eq!(found.id, "TEST-USER-ROUND-TRIP");

        delete_session(&pool, "test-hashed-token")
            .await
            .expect("delete session");
        let gone = get_session_with_user(&pool, "test-hashed-token")
            .await
            .expect("lookup after delete");
        assert!(gone.is_none());

        // Cleanup -- cascades to sessions via ON DELETE CASCADE, though
        // the session row above was already explicitly deleted.
        sqlx::query("DELETE FROM users WHERE id = 'TEST-USER-ROUND-TRIP'")
            .execute(&pool)
            .await
            .expect("cleanup test user");
    }

    /// L6 (2026-09-26 review): logging in again must end the session the
    /// browser's old cookie named, not leave it live for its full TTL --
    /// while leaving the user's sessions on OTHER devices alone.
    #[tokio::test]
    #[ignore = "requires a live database; see the plan's Global Constraints for the \
                DATABASE_URL incantation, then run with `cargo test -p api \
                replace_session_ends_the_replaced_session_but_not_other_devices -- --ignored --test-threads=1`"]
    async fn replace_session_ends_the_replaced_session_but_not_other_devices() {
        use sqlx::postgres::PgPoolOptions;

        let database_url =
            std::env::var("DATABASE_URL").expect("DATABASE_URL must be set to run this test");
        let pool = PgPoolOptions::new()
            .connect(&database_url)
            .await
            .expect("connect to postgres");

        let identity = OidcIdentity {
            sub: "TEST-USER-L6-RELOGIN".to_string(),
            name: Some("Test Rider".to_string()),
            preferred_username: Some("test-rider".to_string()),
            groups: Vec::new(),
        };
        let user = upsert_user(&pool, &identity).await.expect("upsert user");

        insert_session(&pool, "test-l6-this-browser-old", &user.id, 14)
            .await
            .expect("insert this browser's old session");
        insert_session(&pool, "test-l6-other-device", &user.id, 14)
            .await
            .expect("insert other device's session");

        replace_session(
            &pool,
            Some("test-l6-this-browser-old"),
            "test-l6-this-browser-new",
            &user.id,
            14,
            None,
        )
        .await
        .expect("replace session");

        assert!(
            get_session_with_user(&pool, "test-l6-this-browser-old")
                .await
                .expect("lookup old")
                .is_none(),
            "the session the re-login replaced must be gone"
        );
        assert!(
            get_session_with_user(&pool, "test-l6-this-browser-new")
                .await
                .expect("lookup new")
                .is_some(),
            "the new session must resolve"
        );
        assert!(
            get_session_with_user(&pool, "test-l6-other-device")
                .await
                .expect("lookup other device")
                .is_some(),
            "re-login must not end the user's sessions on other devices"
        );

        // No prior cookie at all (first login in this browser) just inserts.
        replace_session(&pool, None, "test-l6-first-login", &user.id, 14, None)
            .await
            .expect("replace with no prior session");
        assert!(
            get_session_with_user(&pool, "test-l6-first-login")
                .await
                .expect("lookup first-login")
                .is_some()
        );

        sqlx::query("DELETE FROM users WHERE id = 'TEST-USER-L6-RELOGIN'")
            .execute(&pool)
            .await
            .expect("cleanup test user");
    }

    /// Reproduces the real gap this fixes: before `prune_expired_sessions`
    /// existed, an expired `sessions` row was excluded from every LOOKUP
    /// (`get_session_with_user`'s own `WHERE expires_at > NOW()`) but
    /// never actually deleted by anything -- the table only ever grew.
    /// Inserts one already-expired row and one still-live row directly
    /// (bypassing `insert_session`, which only ever writes a
    /// future-dated `expires_at`), then asserts the sweep deletes exactly
    /// the expired one and leaves the live one alone.
    #[tokio::test]
    #[ignore = "requires a live database; see the plan's Global Constraints for the \
                DATABASE_URL incantation, then run with `cargo test -p api \
                prune_expired_sessions_deletes_only_rows_past_their_expiry -- --ignored --test-threads=1`"]
    async fn prune_expired_sessions_deletes_only_rows_past_their_expiry() {
        use sqlx::postgres::PgPoolOptions;

        let database_url =
            std::env::var("DATABASE_URL").expect("DATABASE_URL must be set to run this test");
        let pool = PgPoolOptions::new()
            .connect(&database_url)
            .await
            .expect("connect to postgres");

        let identity = OidcIdentity {
            sub: "TEST-USER-SESSION-PRUNE".to_string(),
            name: Some("Test Rider".to_string()),
            preferred_username: Some("test-rider".to_string()),
            groups: Vec::new(),
        };
        let user = upsert_user(&pool, &identity).await.expect("upsert user");

        // An already-expired row -- what a session that outlived its TTL
        // and was never cleaned up looks like today.
        sqlx::query(
            "INSERT INTO sessions (id, user_id, refresh_token, created_at, expires_at) \
             VALUES ($1, $2, NULL, NOW() - INTERVAL '20 days', NOW() - INTERVAL '6 days')",
        )
        .bind("test-expired-session-token")
        .bind(&user.id)
        .execute(&pool)
        .await
        .expect("insert expired session");

        // A still-live row that must survive the sweep untouched.
        insert_session(&pool, "test-live-session-token", &user.id, 14)
            .await
            .expect("insert live session");

        let deleted = prune_expired_sessions(&pool)
            .await
            .expect("prune expired sessions");
        assert_eq!(
            deleted, 1,
            "exactly the one already-expired row should be deleted"
        );

        let expired_gone = get_session_with_user(&pool, "test-expired-session-token")
            .await
            .expect("lookup after prune");
        assert!(expired_gone.is_none());

        let live_still_there = get_session_with_user(&pool, "test-live-session-token")
            .await
            .expect("lookup after prune")
            .expect("live session must survive the sweep");
        assert_eq!(live_still_there.id, "TEST-USER-SESSION-PRUNE");

        // Running the sweep again must be a no-op -- idempotent, not an
        // error, and must not touch the surviving live row.
        let deleted_again = prune_expired_sessions(&pool)
            .await
            .expect("prune expired sessions a second time");
        assert_eq!(deleted_again, 0);

        // Cleanup.
        delete_session(&pool, "test-live-session-token")
            .await
            .expect("delete live session");
        sqlx::query("DELETE FROM users WHERE id = 'TEST-USER-SESSION-PRUNE'")
            .execute(&pool)
            .await
            .expect("cleanup test user");
    }

    #[tokio::test]
    #[ignore = "requires a live database; see the plan's Global Constraints for the \
                DATABASE_URL incantation, then run with `cargo test -p api \
                groups_are_overwritten_not_merged_on_repeat_login -- --ignored --test-threads=1`"]
    async fn groups_are_overwritten_not_merged_on_repeat_login() {
        use sqlx::postgres::PgPoolOptions;

        let database_url =
            std::env::var("DATABASE_URL").expect("DATABASE_URL must be set to run this test");
        let pool = PgPoolOptions::new()
            .connect(&database_url)
            .await
            .expect("connect to postgres");

        let mut identity = OidcIdentity {
            sub: "TEST-USER-GROUPS-OVERWRITE".to_string(),
            name: Some("Test Rider".to_string()),
            preferred_username: Some("test-rider".to_string()),
            groups: vec!["mcp-users".to_string(), "mcp-live-boards".to_string()],
        };
        let user = upsert_user(&pool, &identity)
            .await
            .expect("first login upsert");

        insert_session(&pool, "test-hashed-token-groups", &user.id, 14)
            .await
            .expect("insert session");
        let found = get_session_with_user(&pool, "test-hashed-token-groups")
            .await
            .expect("lookup session")
            .expect("session should exist");
        assert_eq!(
            found.groups,
            vec!["mcp-users".to_string(), "mcp-live-boards".to_string()]
        );

        // Second login, with mcp-live-boards removed in Authentik -- must
        // be reflected exactly, not unioned with the first login's set.
        identity.groups = vec!["mcp-users".to_string()];
        upsert_user(&pool, &identity)
            .await
            .expect("second login upsert");
        let found_again = get_session_with_user(&pool, "test-hashed-token-groups")
            .await
            .expect("lookup session")
            .expect("session should still exist");
        assert_eq!(found_again.groups, vec!["mcp-users".to_string()]);

        delete_session(&pool, "test-hashed-token-groups")
            .await
            .expect("delete session");
        sqlx::query("DELETE FROM users WHERE id = 'TEST-USER-GROUPS-OVERWRITE'")
            .execute(&pool)
            .await
            .expect("cleanup");
    }

    /// M14/L6 (2026-09-26 Repeater Signal review), first half: a session
    /// whose `created_at` predates the owning user's
    /// `sessions_invalidated_at` marker must be rejected by
    /// `get_session_with_user` even though it hasn't expired (`expires_at`
    /// is still far in the future) and the row itself is untouched --
    /// proving the marker check is a REAL, independent rejection path, not
    /// just documentation. Manipulates `sessions_invalidated_at` directly
    /// via raw SQL (bypassing `invalidate_all_sessions_and_reissue`, which
    /// also deletes the row this test needs to keep in place) so this
    /// test isolates the marker comparison alone.
    #[tokio::test]
    #[ignore = "requires a live database; see the plan's Global Constraints for the \
                DATABASE_URL incantation, then run with `cargo test -p api \
                a_session_created_before_the_invalidation_marker_is_rejected_after_it -- \
                --ignored --test-threads=1`"]
    async fn a_session_created_before_the_invalidation_marker_is_rejected_after_it() {
        use sqlx::postgres::PgPoolOptions;

        let database_url =
            std::env::var("DATABASE_URL").expect("DATABASE_URL must be set to run this test");
        let pool = PgPoolOptions::new()
            .connect(&database_url)
            .await
            .expect("connect to postgres");

        let identity = OidcIdentity {
            sub: "TEST-USER-SESSION-REVOKE-BEFORE".to_string(),
            name: Some("Test Rider".to_string()),
            preferred_username: Some("test-rider".to_string()),
            groups: Vec::new(),
        };
        let user = upsert_user(&pool, &identity).await.expect("upsert user");

        insert_session(&pool, "test-session-before-revocation", &user.id, 14)
            .await
            .expect("insert session");

        // Sanity check: valid before any revocation at all.
        assert!(
            get_session_with_user(&pool, "test-session-before-revocation")
                .await
                .expect("lookup before revocation")
                .is_some(),
            "session must be valid before any revocation happens"
        );

        // Simulate a "log out everywhere" (or any future revocation path)
        // that sets the marker to a time AFTER this session's own
        // created_at, without touching the sessions row itself -- proving
        // the marker check alone is what rejects it, independent of
        // expires_at or the row's continued existence.
        sqlx::query("UPDATE users SET sessions_invalidated_at = NOW() WHERE id = $1")
            .bind(&user.id)
            .execute(&pool)
            .await
            .expect("set invalidation marker");

        let rejected = get_session_with_user(&pool, "test-session-before-revocation")
            .await
            .expect("lookup after revocation");
        assert!(
            rejected.is_none(),
            "a session created before sessions_invalidated_at must be rejected after it is set"
        );

        // Cleanup -- cascades sessions via ON DELETE CASCADE.
        sqlx::query("DELETE FROM users WHERE id = 'TEST-USER-SESSION-REVOKE-BEFORE'")
            .execute(&pool)
            .await
            .expect("cleanup test user");
    }

    /// M14/L6, second half: a session created AFTER the marker (e.g. a
    /// fresh login/reissue that happens once revocation has already been
    /// set) must NOT be rejected -- the marker is a "sessions before this
    /// instant are dead" cutoff, not a permanent lockout for the whole
    /// account.
    #[tokio::test]
    #[ignore = "requires a live database; see the plan's Global Constraints for the \
                DATABASE_URL incantation, then run with `cargo test -p api \
                a_session_created_after_the_invalidation_marker_is_not_rejected -- --ignored --test-threads=1`"]
    async fn a_session_created_after_the_invalidation_marker_is_not_rejected() {
        use sqlx::postgres::PgPoolOptions;

        let database_url =
            std::env::var("DATABASE_URL").expect("DATABASE_URL must be set to run this test");
        let pool = PgPoolOptions::new()
            .connect(&database_url)
            .await
            .expect("connect to postgres");

        let identity = OidcIdentity {
            sub: "TEST-USER-SESSION-REVOKE-AFTER".to_string(),
            name: Some("Test Rider".to_string()),
            preferred_username: Some("test-rider".to_string()),
            groups: Vec::new(),
        };
        let user = upsert_user(&pool, &identity).await.expect("upsert user");

        // A revocation that happened in the past...
        sqlx::query(
            "UPDATE users SET sessions_invalidated_at = NOW() - INTERVAL '1 hour' WHERE id = $1",
        )
        .bind(&user.id)
        .execute(&pool)
        .await
        .expect("set invalidation marker in the past");

        // ...followed by a brand-new session, created_at defaulting to
        // NOW() (see insert_session), which is strictly after that marker.
        insert_session(&pool, "test-session-after-revocation", &user.id, 14)
            .await
            .expect("insert session");

        let found = get_session_with_user(&pool, "test-session-after-revocation")
            .await
            .expect("lookup after revocation");
        assert!(
            found.is_some(),
            "a session created after sessions_invalidated_at must not be rejected by it"
        );

        // Cleanup.
        sqlx::query("DELETE FROM users WHERE id = 'TEST-USER-SESSION-REVOKE-AFTER'")
            .execute(&pool)
            .await
            .expect("cleanup test user");
    }

    /// End to end: `invalidate_all_sessions_and_reissue` (the "log out
    /// everywhere" action's backing function) actually ends every prior
    /// session for the user AND hands back a new one that itself resolves
    /// -- proving the same-transaction `NOW()` tie between the marker and
    /// the reissued session's own `created_at` really is resolved by
    /// `get_session_with_user`'s `>=` comparison (see that function's own
    /// doc comment), not just asserted in a comment.
    #[tokio::test]
    #[ignore = "requires a live database; see the plan's Global Constraints for the \
                DATABASE_URL incantation, then run with `cargo test -p api \
                invalidate_all_sessions_and_reissue_ends_every_prior_session_and_reissues_a_working_one \
                -- --ignored --test-threads=1`"]
    async fn invalidate_all_sessions_and_reissue_ends_every_prior_session_and_reissues_a_working_one()
     {
        use sqlx::postgres::PgPoolOptions;

        let database_url =
            std::env::var("DATABASE_URL").expect("DATABASE_URL must be set to run this test");
        let pool = PgPoolOptions::new()
            .connect(&database_url)
            .await
            .expect("connect to postgres");

        let identity = OidcIdentity {
            sub: "TEST-USER-LOGOUT-EVERYWHERE".to_string(),
            name: Some("Test Rider".to_string()),
            preferred_username: Some("test-rider".to_string()),
            groups: Vec::new(),
        };
        let user = upsert_user(&pool, &identity).await.expect("upsert user");

        // Two prior sessions -- standing in for two different devices/
        // browsers the user is currently logged in on.
        insert_session(&pool, "test-device-one", &user.id, 14)
            .await
            .expect("insert session one");
        insert_session(&pool, "test-device-two", &user.id, 14)
            .await
            .expect("insert session two");

        let new_token = invalidate_all_sessions_and_reissue(
            &pool,
            &user.id,
            SessionLifetime::try_new(14, 24, 90).unwrap(),
            chrono::Utc::now(),
            None,
            RevokeOthersOptions::default(),
        )
        .await
        .expect("invalidate and reissue")
        .token;

        // Both prior sessions are gone -- not merely marker-rejected, but
        // actually deleted (immediate, not eventually-consistent).
        assert!(
            get_session_with_user(&pool, "test-device-one")
                .await
                .expect("lookup device one")
                .is_none(),
            "every prior session must be gone after logging out everywhere"
        );
        assert!(
            get_session_with_user(&pool, "test-device-two")
                .await
                .expect("lookup device two")
                .is_none(),
            "every prior session must be gone after logging out everywhere"
        );

        // The freshly reissued session, for the very request that
        // triggered this, must itself resolve -- not be rejected by the
        // marker this same call just set.
        let hashed_new_token = crate::auth::hash_session_token(&new_token);
        let found = get_session_with_user(&pool, &hashed_new_token)
            .await
            .expect("lookup reissued session");
        assert!(
            found.is_some(),
            "the reissued session must itself be valid immediately, not rejected by the very \
             sessions_invalidated_at marker this call just set"
        );

        // Cleanup -- cascades the reissued session via ON DELETE CASCADE.
        sqlx::query("DELETE FROM users WHERE id = 'TEST-USER-LOGOUT-EVERYWHERE'")
            .execute(&pool)
            .await
            .expect("cleanup test user");
    }

    /// "Log out other sessions" must not refresh the login time the
    /// account deletion check reads: the reissued session keeps the
    /// caller's `created_at`, and the calendar feed link and personal
    /// tokens are revoked only when asked.
    #[tokio::test]
    #[expect(
        clippy::too_many_lines,
        reason = "one linear seed, reissue and assert scenario; splitting it would scatter its shared state"
    )]
    #[ignore = "requires a live database; run with `cargo test -p api \
                reissue_keeps_the_login_time -- --ignored --test-threads=1`"]
    async fn reissue_keeps_the_login_time_and_revokes_credentials_only_when_asked() {
        use sqlx::postgres::PgPoolOptions;

        let database_url =
            std::env::var("DATABASE_URL").expect("DATABASE_URL must be set to run this test");
        let pool = PgPoolOptions::new()
            .connect(&database_url)
            .await
            .expect("connect to postgres");
        let identity = OidcIdentity {
            sub: "TEST-USER-REISSUE-KEEPS-LOGIN".to_string(),
            name: Some("Test Rider".to_string()),
            preferred_username: Some("test-rider".to_string()),
            groups: Vec::new(),
        };
        let user = upsert_user(&pool, &identity).await.expect("upsert user");
        let lifetime = SessionLifetime::try_new(14, 24, 90).unwrap();
        let login_at = chrono::Utc::now() - chrono::Duration::hours(2);
        let authenticated_at = Some(login_at - chrono::Duration::hours(1));
        sqlx::query(
            "INSERT INTO unlisted_links (token_hash, resource_type, resource_id, created_by) \
             VALUES ('reissue-feed', 'calendar_feed', $1, $1)",
        )
        .bind(&user.id)
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO personal_api_tokens (user_id, name, token_hash, hint, scopes, expires_at) \
             VALUES ($1, 'Display', sha256(convert_to('reissue-ptok', 'UTF8')), 'AbC1', \
                     '{lines:read}', NOW() + INTERVAL '90 days')",
        )
        .bind(&user.id)
        .execute(&pool)
        .await
        .unwrap();

        sqlx::query(
            "INSERT INTO delegated_grants (user_id, client, client_display_name, scopes) \
             VALUES ($1, 'ds-mcp', 'Assistant', '{journeys:read}')",
        )
        .bind(&user.id)
        .execute(&pool)
        .await
        .unwrap();

        // Default options: the session keeps its login time, and the feed
        // link and the token are left alone.
        let token = invalidate_all_sessions_and_reissue(
            &pool,
            &user.id,
            lifetime,
            login_at,
            authenticated_at,
            RevokeOthersOptions::default(),
        )
        .await
        .expect("reissue")
        .token;
        let session = get_session_with_user(&pool, &crate::auth::hash_session_token(&token))
            .await
            .unwrap()
            .expect("the reissued session resolves");
        assert!(
            (session.session_created_at - login_at)
                .num_milliseconds()
                .abs()
                < 5,
            "the reissued session keeps the caller's login time"
        );
        assert_eq!(
            session
                .session_authenticated_at
                .map(|at| at.timestamp_millis()),
            authenticated_at.map(|at| at.timestamp_millis()),
            "and when the user last authenticated"
        );
        let live_links: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM unlisted_links WHERE token_hash = 'reissue-feed' AND revoked_at IS NULL",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        let live_tokens: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM personal_api_tokens WHERE user_id = $1 AND revoked_at IS NULL",
        )
        .bind(&user.id)
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!((live_links, live_tokens), (1, 1));
        // The marker is the (older) login time, so the grant's `not_before`
        // is what refuses a delegated token issued since that login.
        let refused_since_login: bool = sqlx::query_scalar(
            "SELECT not_before > NOW() - INTERVAL '1 minute' FROM delegated_grants WHERE user_id = $1",
        )
        .bind(&user.id)
        .fetch_one(&pool)
        .await
        .unwrap();
        assert!(
            refused_since_login,
            "delegated tokens issued before the reissue are refused"
        );

        // Asked to: both go.
        invalidate_all_sessions_and_reissue(
            &pool,
            &user.id,
            lifetime,
            login_at,
            authenticated_at,
            RevokeOthersOptions {
                calendar_feed: true,
                personal_tokens: true,
                ..RevokeOthersOptions::default()
            },
        )
        .await
        .expect("reissue with revocation");
        let live_links: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM unlisted_links WHERE token_hash = 'reissue-feed' AND revoked_at IS NULL",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        let live_tokens: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM personal_api_tokens WHERE user_id = $1 AND revoked_at IS NULL",
        )
        .bind(&user.id)
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!((live_links, live_tokens), (0, 0));

        sqlx::query("DELETE FROM users WHERE id = 'TEST-USER-REISSUE-KEEPS-LOGIN'")
            .execute(&pool)
            .await
            .expect("cleanup test user");
    }

    /// Whether the unlisted link `hash` is still live.
    async fn link_live(pool: &PgPool, hash: &str) -> bool {
        sqlx::query_scalar::<_, i64>(
            "SELECT COUNT(*) FROM unlisted_links WHERE token_hash = $1 AND revoked_at IS NULL",
        )
        .bind(hash)
        .fetch_one(pool)
        .await
        .unwrap()
            == 1
    }

    /// Whether `owner` still has a live group invite link.
    async fn invite_live(pool: &PgPool, owner: &str) -> bool {
        sqlx::query_scalar::<_, i64>(
            "SELECT COUNT(*) FROM group_invite_links \
             WHERE created_by = $1 AND revoked_at IS NULL",
        )
        .bind(owner)
        .fetch_one(pool)
        .await
        .unwrap()
            == 1
    }

    /// The two users of the share and invite link test; returns their ids.
    async fn links_test_users(pool: &PgPool) -> Vec<String> {
        let mut ids = Vec::new();
        for sub in ["TEST-USER-LINKS-A", "TEST-USER-LINKS-B"] {
            let identity = OidcIdentity {
                sub: sub.to_string(),
                name: None,
                preferred_username: Some(sub.to_lowercase()),
                groups: Vec::new(),
            };
            ids.push(upsert_user(pool, &identity).await.expect("upsert user").id);
        }
        ids
    }

    /// Removes what the share and invite link test created.
    async fn links_test_cleanup(pool: &PgPool, groups: &[&String], user_ids: &[String]) {
        sqlx::query("DELETE FROM unlisted_links WHERE token_hash LIKE 'links-%'")
            .execute(pool)
            .await
            .unwrap();
        for group in groups {
            sqlx::query("DELETE FROM groups WHERE id = $1")
                .bind(group)
                .execute(pool)
                .await
                .unwrap();
        }
        sqlx::query("DELETE FROM users WHERE id = ANY($1)")
            .bind(user_ids)
            .execute(pool)
            .await
            .unwrap();
    }

    /// `revokeShareLinks` and `revokeInviteLinks` each end only their own
    /// kind of link, and only the caller's: the calendar feed (its own
    /// flag), any other resource type and another user's links are untouched.
    #[tokio::test]
    #[ignore = "requires a live database; run with `cargo test -p api \
                reissue_revokes_share_and_invite_links -- --ignored --test-threads=1`"]
    async fn reissue_revokes_share_and_invite_links_separately_and_only_the_callers() {
        use sqlx::postgres::PgPoolOptions;

        let database_url =
            std::env::var("DATABASE_URL").expect("DATABASE_URL must be set to run this test");
        let pool = PgPoolOptions::new()
            .connect(&database_url)
            .await
            .expect("connect to postgres");
        let ids = links_test_users(&pool).await;
        let (a, b) = (ids[0].clone(), ids[1].clone());
        let lifetime = SessionLifetime::try_new(14, 24, 90).unwrap();
        let login_at = chrono::Utc::now() - chrono::Duration::hours(1);
        let authenticated_at = None;
        for (hash, kind, resource, owner) in [
            ("links-a-feed", "calendar_feed", a.as_str(), a.as_str()),
            ("links-a-share", "journey", "TEST-LINKS-J1", a.as_str()),
            ("links-b-share", "journey", "TEST-LINKS-J2", b.as_str()),
            ("links-a-other", "widget-links", "TEST-LINKS-W1", a.as_str()),
        ] {
            sqlx::query(
                "INSERT INTO unlisted_links (token_hash, resource_type, resource_id, created_by) \
                 VALUES ($1, $2, $3, $4)",
            )
            .bind(hash)
            .bind(kind)
            .bind(resource)
            .bind(owner)
            .execute(&pool)
            .await
            .unwrap();
        }
        let group_a = crate::data::groups::create_group(&pool, "Links test", &a)
            .await
            .unwrap();
        crate::data::groups::rotate_invite_link(&pool, &group_a, &a)
            .await
            .unwrap();
        let group_b = crate::data::groups::create_group(&pool, "Links test B", &b)
            .await
            .unwrap();
        crate::data::groups::rotate_invite_link(&pool, &group_b, &b)
            .await
            .unwrap();

        // Default: sessions only.
        invalidate_all_sessions_and_reissue(
            &pool,
            &a,
            lifetime,
            login_at,
            authenticated_at,
            RevokeOthersOptions::default(),
        )
        .await
        .unwrap();
        assert!(link_live(&pool, "links-a-feed").await);
        assert!(link_live(&pool, "links-a-share").await);
        assert!(invite_live(&pool, &a).await);

        // Share links only: a's journey link goes; the feed, a's invite
        // link and b's links stay.
        invalidate_all_sessions_and_reissue(
            &pool,
            &a,
            lifetime,
            login_at,
            authenticated_at,
            RevokeOthersOptions {
                share_links: true,
                ..RevokeOthersOptions::default()
            },
        )
        .await
        .unwrap();
        assert!(link_live(&pool, "links-a-feed").await);
        assert!(!link_live(&pool, "links-a-share").await);
        // Only the journey type: another resource type of a's survives.
        assert!(link_live(&pool, "links-a-other").await);
        assert!(link_live(&pool, "links-b-share").await);
        assert!(invite_live(&pool, &a).await);
        assert!(invite_live(&pool, &b).await);

        // Invite links only: a's invite link goes; the feed and b's stay.
        invalidate_all_sessions_and_reissue(
            &pool,
            &a,
            lifetime,
            login_at,
            authenticated_at,
            RevokeOthersOptions {
                invite_links: true,
                ..RevokeOthersOptions::default()
            },
        )
        .await
        .unwrap();
        assert!(link_live(&pool, "links-a-feed").await);
        assert!(!invite_live(&pool, &a).await);
        assert!(invite_live(&pool, &b).await);
        assert!(link_live(&pool, "links-b-share").await);

        links_test_cleanup(&pool, &[&group_a, &group_b], &ids).await;
    }

    /// `revoke_all_sessions` (admin revoke, back-channel logout) ends every
    /// session the user holds and issues none; an unknown user is `None`,
    /// not an error; a login after the revocation works normally.
    #[tokio::test]
    #[ignore = "requires a live database; run with `cargo test -p api \
                revoke_all_sessions -- --ignored --test-threads=1`"]
    async fn revoke_all_sessions_ends_every_session_and_a_later_login_still_works() {
        use sqlx::postgres::PgPoolOptions;

        let database_url =
            std::env::var("DATABASE_URL").expect("DATABASE_URL must be set to run this test");
        let pool = PgPoolOptions::new()
            .connect(&database_url)
            .await
            .expect("connect to postgres");

        let identity = OidcIdentity {
            sub: "TEST-USER-REVOKE-ALL".to_string(),
            name: None,
            preferred_username: Some("Revoke-All-User".to_string()),
            groups: Vec::new(),
        };
        let user = upsert_user(&pool, &identity).await.expect("upsert user");
        insert_session(&pool, "test-revoke-all-one", &user.id, 14)
            .await
            .expect("insert session one");
        insert_session(&pool, "test-revoke-all-two", &user.id, 14)
            .await
            .expect("insert session two");

        assert_eq!(
            find_user_ids_by_username(&pool, " revoke-all-user ")
                .await
                .expect("lookup by username"),
            vec![user.id.clone()]
        );

        let deleted =
            revoke_all_sessions(&pool, &user.id, crate::data::delegated::RevokeReason::Admin)
                .await
                .expect("revoke all");
        assert_eq!(deleted.map(|revoked| revoked.sessions_deleted), Some(2));
        for id in ["test-revoke-all-one", "test-revoke-all-two"] {
            assert!(
                get_session_with_user(&pool, id)
                    .await
                    .expect("lookup")
                    .is_none(),
                "{id} must be gone after revoke_all_sessions"
            );
        }

        assert_eq!(
            revoke_all_sessions(
                &pool,
                "TEST-USER-REVOKE-ALL-DOES-NOT-EXIST",
                crate::data::delegated::RevokeReason::Admin,
            )
            .await
            .expect("revoke unknown user"),
            None
        );

        // A fresh login afterwards (a later transaction, so a later NOW())
        // is not caught by the marker.
        insert_session(&pool, "test-revoke-all-after", &user.id, 14)
            .await
            .expect("insert session after");
        assert!(
            get_session_with_user(&pool, "test-revoke-all-after")
                .await
                .expect("lookup after")
                .is_some()
        );

        sqlx::query("DELETE FROM users WHERE id = 'TEST-USER-REVOKE-ALL'")
            .execute(&pool)
            .await
            .expect("cleanup test user");
    }
}

#[cfg(test)]
mod sliding_session_db_tests {
    use sqlx::PgPool;

    use super::*;

    const LIFETIME: SessionLifetime = SessionLifetime {
        idle_days: 14,
        extend_throttle_hours: 24,
        max_age_days: 90,
    };

    async fn user(pool: &PgPool) -> String {
        let identity = OidcIdentity {
            sub: "TEST-USER-SLIDING".to_string(),
            name: None,
            preferred_username: None,
            groups: Vec::new(),
        };
        upsert_user(pool, &identity).await.expect("upsert user").id
    }

    /// A session row signed in `age` ago, expiring at `expires_at` (SQL).
    async fn session(pool: &PgPool, id: &str, user_id: &str, age: &str, expires_at: &str) {
        sqlx::query(&format!(
            "INSERT INTO sessions (id, user_id, refresh_token, created_at, expires_at) \
             VALUES ($1, $2, NULL, NOW() - INTERVAL '{age}', {expires_at})"
        ))
        .bind(id)
        .bind(user_id)
        .execute(pool)
        .await
        .expect("insert session");
    }

    /// Seconds from the database's `NOW()` to the session's expiry.
    async fn expires_in_secs(pool: &PgPool, id: &str) -> Option<i64> {
        sqlx::query_scalar::<_, i64>(
            "SELECT ROUND(EXTRACT(EPOCH FROM expires_at - NOW()))::bigint \
             FROM sessions WHERE id = $1",
        )
        .bind(id)
        .fetch_optional(pool)
        .await
        .expect("read expiry")
    }

    const DAY: i64 = 24 * 60 * 60;

    #[sqlx::test(migrator = "ds_store::migrate::MIGRATOR")]
    #[ignore = "needs DATABASE_URL (a role that can create databases)"]
    async fn a_due_session_slides_to_the_idle_timeout_from_now(pool: PgPool) {
        let user_id = user(&pool).await;
        session(
            &pool,
            "due",
            &user_id,
            "3 days",
            "NOW() + INTERVAL '11 days'",
        )
        .await;

        let found = get_session_with_user(&pool, "due")
            .await
            .expect("lookup")
            .expect("live");
        assert!(LIFETIME.extension_due(
            found.session_created_at,
            found.session_expires_at,
            found.checked_at
        ));
        assert!(
            extend_session(&pool, "due", LIFETIME)
                .await
                .expect("extend")
                .is_some()
        );
        assert_eq!(expires_in_secs(&pool, "due").await, Some(14 * DAY));
    }

    #[sqlx::test(migrator = "ds_store::migrate::MIGRATOR")]
    #[ignore = "needs DATABASE_URL (a role that can create databases)"]
    async fn a_session_moved_within_the_throttle_is_left_alone(pool: PgPool) {
        let user_id = user(&pool).await;
        // Last moved 23 hours ago.
        session(
            &pool,
            "fresh",
            &user_id,
            "5 days",
            "NOW() + INTERVAL '14 days' - INTERVAL '23 hours'",
        )
        .await;
        assert!(
            extend_session(&pool, "fresh", LIFETIME)
                .await
                .expect("extend")
                .is_none()
        );
        assert_eq!(
            expires_in_secs(&pool, "fresh").await,
            Some(14 * DAY - 23 * 60 * 60)
        );

        // The first slide of a due session moves it; a second right after
        // (a concurrent request's retry) finds it no longer due.
        session(
            &pool,
            "twice",
            &user_id,
            "5 days",
            "NOW() + INTERVAL '1 day'",
        )
        .await;
        assert!(
            extend_session(&pool, "twice", LIFETIME)
                .await
                .expect("first")
                .is_some()
        );
        assert!(
            extend_session(&pool, "twice", LIFETIME)
                .await
                .expect("second")
                .is_none()
        );
    }

    #[sqlx::test(migrator = "ds_store::migrate::MIGRATOR")]
    #[ignore = "needs DATABASE_URL (a role that can create databases)"]
    async fn a_session_never_slides_past_its_absolute_cap(pool: PgPool) {
        let user_id = user(&pool).await;
        // Signed in 85 days ago: the cap is 5 days away, not 14.
        session(
            &pool,
            "old",
            &user_id,
            "85 days",
            "NOW() + INTERVAL '2 days'",
        )
        .await;
        assert!(
            extend_session(&pool, "old", LIFETIME)
                .await
                .expect("extend")
                .is_some()
        );
        assert_eq!(expires_in_secs(&pool, "old").await, Some(5 * DAY));
        // At the cap: never due again.
        assert!(
            extend_session(&pool, "old", LIFETIME)
                .await
                .expect("extend at cap")
                .is_none()
        );
        assert_eq!(expires_in_secs(&pool, "old").await, Some(5 * DAY));
    }

    #[sqlx::test(migrator = "ds_store::migrate::MIGRATOR")]
    #[ignore = "needs DATABASE_URL (a role that can create databases)"]
    async fn an_expired_deleted_or_revoked_session_is_never_brought_back(pool: PgPool) {
        let user_id = user(&pool).await;
        session(
            &pool,
            "expired",
            &user_id,
            "20 days",
            "NOW() - INTERVAL '1 hour'",
        )
        .await;
        assert!(
            extend_session(&pool, "expired", LIFETIME)
                .await
                .expect("extend expired")
                .is_none()
        );
        assert!(
            get_session_with_user(&pool, "expired")
                .await
                .expect("lookup")
                .is_none()
        );

        // Logged out: the row is gone, so there's nothing to move.
        session(
            &pool,
            "gone",
            &user_id,
            "3 days",
            "NOW() + INTERVAL '1 day'",
        )
        .await;
        delete_session(&pool, "gone").await.expect("logout");
        assert!(
            extend_session(&pool, "gone", LIFETIME)
                .await
                .expect("extend deleted")
                .is_none()
        );

        // Behind the user's revocation marker (a row that outlived it).
        session(
            &pool,
            "revoked",
            &user_id,
            "3 days",
            "NOW() + INTERVAL '1 day'",
        )
        .await;
        sqlx::query("UPDATE users SET sessions_invalidated_at = NOW() WHERE id = $1")
            .bind(&user_id)
            .execute(&pool)
            .await
            .expect("set marker");
        assert!(
            extend_session(&pool, "revoked", LIFETIME)
                .await
                .expect("extend revoked")
                .is_none()
        );
        assert_eq!(expires_in_secs(&pool, "revoked").await, Some(DAY));
    }
}
