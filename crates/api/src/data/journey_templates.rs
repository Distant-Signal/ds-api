//! Durable journey templates (Phase B, on-demand only) -- see
//! docs/superpowers/specs/2026-09-22-reusable-repeating-journeys-design.md
//! §2.2, §8 and
//! docs/superpowers/plans/2026-09-22-reusable-journeys-phaseB-durable-templates-plan.md.
//! This module owns `journey_templates`/`journey_template_legs` entirely --
//! it never reaches into `crate::data::journeys`'s private `insert_journey`/
//! `insert_leg` helpers (see this plan's own Global Constraints); it does
//! its own `journeys`/`journey_legs` writes for [`materialize_template`],
//! and reuses exactly two existing `journeys.rs` functions unchanged:
//! [`crate::data::journeys::journey_owner`] (ownership check for the
//! promote-from-journey path) and
//! [`crate::data::journeys::list_legs_for_journey`] (reads the source
//! journey's own legs back for that same path).
//!
//! **Phase C columns, present but inert**: `days_of_week`/`active`/
//! `starts_on`/`ends_on`/`default_match_mode`/`auto_commit_rule` are all
//! read and written by this module's CRUD functions (so a future Phase C
//! UI/sweep has somewhere to read/write without a second migration), but
//! [`materialize_template`] never inspects any of them -- every leg it
//! mints is unconditionally `match_mode = 'unmatched'`.

use chrono::{DateTime, NaiveDate, NaiveTime, Utc};
use common::TimeWindow;
use serde::Serialize;
use sqlx::PgPool;

/// One `journey_templates` row, unresolved -- backs the ownership check
/// every write route folds a read through, and (via
/// [`get_owned_template`]) the detail route's own header fields.
#[derive(Debug, Clone, sqlx::FromRow)]
pub struct JourneyTemplateRow {
    pub id: i64,
    /// `journey_templates.public_id` (DS-534).
    pub public_id: String,
    pub user_id: String,
    pub custom_name: Option<String>,
    pub days_of_week: Option<i16>,
    pub active: bool,
    pub starts_on: Option<NaiveDate>,
    pub ends_on: Option<NaiveDate>,
    pub default_match_mode: String,
    pub auto_commit_rule: Option<String>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
    /// Regular journeys (phase 1): the target's stations, with names.
    pub origin_crs: Option<String>,
    pub origin_name: Option<String>,
    pub destination_crs: Option<String>,
    pub destination_name: Option<String>,
    /// `depart_after` or `arrive_by`; `None` for a template without a
    /// target (made before phase 1, or with the per-leg editor).
    pub target_kind: Option<String>,
    pub target_time: Option<NaiveTime>,
    pub target_day_offset: i16,
    pub plan_options: Option<sqlx::types::Json<serde_json::Value>>,
    pub usual_itinerary: Option<sqlx::types::Json<serde_json::Value>>,
    pub paired_template_id: Option<i64>,
    /// `public_id` of `paired_template_id` (DS-534), read in the same
    /// statement.
    pub paired_template_public_id: Option<String>,
    /// Minutes to get to the station, for the leave-by (phase 2).
    pub station_buffer_minutes: Option<i16>,
    /// Whether it skips its owner's bank holidays (phase 5).
    pub skip_bank_holidays: bool,
    /// The date it runs again on, when paused until one (R1).
    pub paused_until: Option<NaiveDate>,
}

impl JourneyTemplateRow {
    /// The target, when the template has one.
    pub fn target(&self) -> Option<crate::data::regular_journeys::TemplateTarget> {
        Some(crate::data::regular_journeys::TemplateTarget {
            kind: self.target_kind.clone()?,
            time: self.target_time?,
            day_offset: self.target_day_offset,
        })
    }
}

/// One `journey_template_legs` row plus resolved station names -- same
/// `LEFT JOIN stations ... ON s.crs = UPPER(...)` mechanism
/// `journeys::JourneyLegWithNamesRow` already uses, same "`None` means no
/// reference row for that code, not no leg" contract.
#[derive(Debug, Clone, sqlx::FromRow)]
pub struct JourneyTemplateLegWithNamesRow {
    pub id: i64,
    pub template_id: i64,
    pub leg_order: i32,
    pub origin_crs: Option<String>,
    pub origin_name: Option<String>,
    pub destination_crs: Option<String>,
    pub destination_name: Option<String>,
    pub depart_after: Option<NaiveTime>,
    pub depart_before: Option<NaiveTime>,
    pub arrive_after: Option<NaiveTime>,
    pub arrive_before: Option<NaiveTime>,
}

/// One row of `GET /JourneyTemplates/mine` -- deliberately lighter than the
/// full detail response, mirroring `journeys::JourneyListItem`'s own
/// "list is lighter than detail" split. Summarizes a multi-leg template as
/// "first leg's origin -> last leg's destination," the same rollup
/// `app/journeys/[id]/page.tsx`'s `defaultJourneyTitle` computes client-side
/// for a journey with no `customName` -- computed server-side here instead
/// since a list row has no per-leg detail to compute it from client-side.
#[derive(Debug, Clone, sqlx::FromRow, Serialize, ts_rs::TS)]
#[serde(rename_all = "camelCase")]
pub struct JourneyTemplateListItem {
    // Deprecated (DS-534): use `public_id`.
    pub id: i64,
    // The regular journey's opaque id (`r_...`).
    pub public_id: String,
    pub custom_name: Option<String>,
    pub created_at: DateTime<Utc>,
    pub leg_count: i64,
    pub first_origin_crs: Option<String>,
    pub first_origin_name: Option<String>,
    pub last_destination_crs: Option<String>,
    pub last_destination_name: Option<String>,
    pub active: bool,
    pub days_of_week: Option<i16>,
    /// `"manual"` or `"auto"`, as `GET /JourneyTemplates/{id}` serves it.
    #[ts(as = "crate::ts_values::TemplateMatchMode")]
    pub default_match_mode: String,
    /// The next London date the sweep will add this template's journey on:
    /// `None` when it is paused, not recurring, past its `endsOn`, or has
    /// no matching day left (`regular_journeys::TemplateDates::next_run_on`).
    pub next_run_on: Option<NaiveDate>,
    /// Whether any leg has no departure or arrival time at all. Such a leg
    /// gets no reminder and can't be picked for automatically, so the list
    /// asks for times.
    pub has_open_legs: bool,
    /// Regular journeys (phase 1, additive): the target's stations (with
    /// names), the target, the paired return template, the recurrence
    /// window, the next date and the skipped dates. The target fields are
    /// `null` for a template without a target.
    pub origin_crs: Option<String>,
    pub origin_name: Option<String>,
    pub destination_crs: Option<String>,
    pub destination_name: Option<String>,
    pub target: Option<crate::data::regular_journeys::TemplateTarget>,
    // Deprecated (DS-534): use `paired_template_public_id`.
    pub paired_template_id: Option<i64>,
    // The pair's opaque id; `null` with `paired_template_id`.
    pub paired_template_public_id: Option<String>,
    pub starts_on: Option<NaiveDate>,
    pub ends_on: Option<NaiveDate>,
    /// The next due date on or after London's today that isn't skipped,
    /// and isn't today once today's journey has started: the date "Skip
    /// next" skips. `None` when paused, not recurring or past `endsOn`.
    pub next_date: Option<NaiveDate>,
    /// Skipped dates from today on, ascending.
    pub skipped_dates: Vec<NaiveDate>,
    /// Bank holidays (phase 5, additive): whether the template skips the
    /// bank holidays of its owner's division (default true), and the dates
    /// it passes over before `nextDate`, ascending, with why
    /// (`regular_journeys::TemplateDates::next_skips`).
    pub skip_bank_holidays: bool,
    pub next_skips: Vec<crate::data::regular_journeys::NextSkip>,
    /// The next 8 scheduled dates from today, due or skipped, each with
    /// its skip reason or `null` (additive; a superset of `nextSkips`).
    /// The reasons may grow: show one you don't know as skipped.
    pub upcoming_dates: Vec<crate::data::regular_journeys::UpcomingDate>,
    /// Paused until this date (additive): no journey is made for a date
    /// before it, and it runs again on it with nothing to do. `null` when
    /// not paused that way (`active: false` is the pause with no end).
    pub paused_until: Option<NaiveDate>,
    /// The recurrence pattern (R2, additive): `"weekly"` (the weekdays)
    /// or `"dates"` (only `extraDates`); every `intervalWeeks` weeks from
    /// the week of `anchorWeek` (a Monday, `null` every week); and the
    /// dates it also runs on, from today on. A kind this client doesn't
    /// know: show its next dates, not its days.
    #[ts(as = "crate::ts_values::RecurrenceKind")]
    pub recurrence_kind: String,
    pub interval_weeks: i16,
    pub anchor_week: Option<NaiveDate>,
    pub extra_dates: Vec<NaiveDate>,
    /// A different time on some days (R3, additive): each weekday's own
    /// target, weekday order; empty for none. See
    /// `data::day_overrides`.
    pub day_overrides: Vec<crate::data::day_overrides::DayOverrideSummary>,
}

/// [`list_templates_for_user`]'s row, before its dates are worked out
/// (`regular_journeys::template_dates`).
#[derive(Debug, sqlx::FromRow)]
struct JourneyTemplateListRow {
    id: i64,
    public_id: String,
    custom_name: Option<String>,
    created_at: DateTime<Utc>,
    leg_count: i64,
    first_origin_crs: Option<String>,
    first_origin_name: Option<String>,
    last_destination_crs: Option<String>,
    last_destination_name: Option<String>,
    active: bool,
    days_of_week: Option<i16>,
    default_match_mode: String,
    starts_on: Option<NaiveDate>,
    ends_on: Option<NaiveDate>,
    has_open_legs: bool,
    /// Skipped dates (`journey_template_skipped_dates`) from today on.
    skipped_dates: Vec<NaiveDate>,
    skip_bank_holidays: bool,
    paused_until: Option<NaiveDate>,
    recurrence_kind: String,
    interval_weeks: i16,
    anchor_week: Option<NaiveDate>,
    extra_dates: Vec<NaiveDate>,
    origin_crs: Option<String>,
    origin_name: Option<String>,
    destination_crs: Option<String>,
    destination_name: Option<String>,
    target_kind: Option<String>,
    target_time: Option<NaiveTime>,
    target_day_offset: i16,
    paired_template_id: Option<i64>,
    paired_template_public_id: Option<String>,
}

/// How far either side of a train's booked departure the departure window
/// of a template leg promoted from that train reaches
/// ([`window_around_departure`]). Five minutes keeps a routine retiming of
/// a minute or two inside the window, while a window of ten minutes in all
/// holds at most one train on a route with a train every ten minutes or
/// more. That matters because the sweep's auto pick, run two hours ahead,
/// takes the first train still to come inside the window: a wider window on
/// a busy route would pick an earlier train than the one the user took.
pub const PROMOTED_DEPARTURE_SLACK_MINUTES: i64 = 5;

/// The departure window `(after, before)` for a template leg promoted from
/// a train booked to leave at `departs`: [`PROMOTED_DEPARTURE_SLACK_MINUTES`]
/// either side, clamped to the same day so the window never wraps past
/// midnight (a wrapped window would have `after > before` and match
/// nothing).
pub fn window_around_departure(departs: NaiveTime) -> (NaiveTime, NaiveTime) {
    let slack = chrono::Duration::minutes(PROMOTED_DEPARTURE_SLACK_MINUTES);
    let (after, wrapped_back) = departs.overflowing_sub_signed(slack);
    let (before, wrapped_forward) = departs.overflowing_add_signed(slack);
    let after = if wrapped_back == 0 {
        after
    } else {
        NaiveTime::MIN
    };
    let before = if wrapped_forward == 0 {
        before
    } else {
        NaiveTime::from_hms_opt(23, 59, 59).unwrap_or(departs)
    };
    (after, before)
}

/// Whether a template leg has none of its four time bounds. The sweep has
/// no window to remind or pick for on such a leg, so `"auto"` is refused
/// for a template with one ([`validate_auto_mode_legs`]).
pub fn leg_is_fully_open(leg: &TemplateLegInput) -> bool {
    leg.depart_after.is_none()
        && leg.depart_before.is_none()
        && leg.arrive_after.is_none()
        && leg.arrive_before.is_none()
}

/// The error for `"auto"` mode on a template with a leg that has no time:
/// without one, the sweep would pick the first train of the day.
pub const AUTO_NEEDS_TIMES_MESSAGE: &str =
    "Add a departure or arrival time to each leg so we can pick your train.";

/// Refuses `default_match_mode = "auto"` when any leg is fully open
/// ([`leg_is_fully_open`]). `"manual"` accepts any legs.
pub fn validate_auto_mode_legs(
    default_match_mode: &str,
    legs: &[TemplateLegInput],
) -> Result<(), String> {
    if default_match_mode == "auto" && legs.iter().any(leg_is_fully_open) {
        return Err(AUTO_NEEDS_TIMES_MESSAGE.to_string());
    }
    Ok(())
}

/// User-facing validation for a manually-entered template leg's
/// origin/destination/window bounds -- same 3-letter CRS check as
/// `journeys::validate_window_leg`, deliberately WITHOUT that function's
/// "at least one window bound set" requirement. See this plan's Judgment
/// Call 2 for the full reasoning: a template leg is never itself
/// "matched," so the ambiguity that rule exists to prevent for an ordinary
/// journey leg doesn't apply here. Not called at all for a leg produced by
/// the promote-from-journey path (Task 3's route handles that leg
/// separately -- see [`create_template`]'s own doc comment).
///
/// The `after > before` check on each window IS shared with
/// `journeys::validate_window_leg`, however -- 2026-09 security/bug review
/// (Repeater Signal) Medium finding M12: this function used to validate
/// only the CRS codes, never the window bounds a template leg carries
/// (`depart_window`/`arrive_window`, the same fields `validate_window_leg`
/// checks). A backwards window (`after` later than `before`) is exactly as
/// dead here as it is for an ordinary journey leg -- every schedule query
/// built from these bounds is an inclusive range filter, so `after >
/// before` can never match any real calling point -- but a template leg
/// silently persisting one meant it would sweep-mint a fresh occurrence
/// every single day that could never resolve a train, with no error ever
/// surfaced to the user who typed it.
pub fn validate_template_leg(
    origin_crs: &str,
    destination_crs: &str,
    depart_window: &TimeWindow,
    arrive_window: &TimeWindow,
) -> Result<(), String> {
    // 2026-09 Signal Box Audit Low finding: this was `.trim().len() != 3`,
    // a UTF-8 BYTE-length check, not a character check -- a multi-byte
    // character could pass while not being a real CRS code. Fixed to
    // match `routes::trains::normalize_crs`'s own check, same fix applied
    // to `journeys::validate_window_leg`/`validate_known_train_overrides`
    // for the identical bug.
    if !is_three_letter_crs(origin_crs) {
        return Err(
            "Enter a valid origin station. Station codes are three letters, like WOK or EUS."
                .to_string(),
        );
    }
    if !is_three_letter_crs(destination_crs) {
        return Err(
            "Enter a valid destination station. Station codes are three letters, like WOK or \
             EUS."
                .to_string(),
        );
    }
    // Deliberately no "at least one bound set" check here -- see this
    // function's own doc comment -- but a bound that IS set on both ends
    // of the same window must still be a real, matchable range.
    if let (Some(after), Some(before)) = (depart_window.after, depart_window.before)
        && after > before
    {
        return Err(
            "The earliest departure time must not be later than the latest departure time."
                .to_string(),
        );
    }
    if let (Some(after), Some(before)) = (arrive_window.after, arrive_window.before)
        && after > before
    {
        return Err(
            "The earliest arrival time must not be later than the latest arrival time.".to_string(),
        );
    }
    Ok(())
}

/// A real 3-letter station code, ASCII-alphabetic only, case-insensitive --
/// same check as `routes::trains::normalize_crs`/
/// `journeys::is_three_letter_crs` (each module keeps its own private
/// copy rather than reaching across the module boundary, matching this
/// codebase's existing convention for this exact check).
fn is_three_letter_crs(crs: &str) -> bool {
    let trimmed = crs.trim();
    trimmed.chars().count() == 3 && trimmed.chars().all(|c| c.is_ascii_alphabetic())
}

/// Upper bound on how many legs a single template `POST`/`PUT` body may
/// carry (Low finding #6 of the 2026-09-25 review's deferred user-area
/// pass). Before this cap, `post_journey_template`'s `Manual` variant and
/// `put_journey_template` both accepted a caller-supplied `legs: Vec<_>` of
/// unbounded length and looped it straight into [`create_template`]/
/// [`replace_template`]'s one-`INSERT`-per-leg transaction -- the same
/// "unbounded array, unbounded per-row insert cost" shape
/// `routes::preferences::MAX_PINNED_ITEMS` already exists to cap for pinned
/// lines/stations/operators (see that constant's own doc comment).
///
/// A real journey template is a repeating COMMUTE pattern (design doc §2.2)
/// -- a multi-leg interchange journey rarely has more than two or three
/// legs in practice. 20 is generous headroom over any real use (more legs
/// than most people take in a week of commuting) while still bounding the
/// per-request insert cost to something small and fixed.
pub const MAX_LEGS_PER_TEMPLATE: usize = 20;

/// Returns a clean, user-facing error when `leg_count` exceeds
/// [`MAX_LEGS_PER_TEMPLATE`] -- called by both `post_journey_template`
/// (`Manual` mode) and `put_journey_template` before either ever reaches
/// [`create_template`]/[`replace_template`]'s per-row insert loop.
pub fn validate_leg_count(leg_count: usize) -> Result<(), String> {
    if leg_count > MAX_LEGS_PER_TEMPLATE {
        return Err(format!(
            "A template can have at most {MAX_LEGS_PER_TEMPLATE} legs ({leg_count} submitted)."
        ));
    }
    Ok(())
}

/// How many journey templates one user may own (2026-09-26 review, L10).
/// Same reasoning -- and so the same value -- as
/// `custom_lines::MAX_CUSTOM_LINES_PER_USER`: a template is not a storage
/// cost, it's RECURRING work (`notifier` materializes every active template
/// into a real journey, with live train subscriptions, on its own schedule,
/// forever), so unbounded creation is unbounded background load for the
/// whole system. 50 is far above any real commute pattern count.
pub const MAX_JOURNEY_TEMPLATES_PER_USER: i64 = 50;

/// How many templates `user_id` currently owns, for
/// [`MAX_JOURNEY_TEMPLATES_PER_USER`] enforcement.
pub async fn count_templates_for_user(pool: &PgPool, user_id: &str) -> anyhow::Result<i64> {
    let count: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM journey_templates WHERE user_id = $1")
            .bind(user_id)
            .fetch_one(pool)
            .await?;
    Ok(count)
}

/// User-facing validation for a template's recurrence fields
/// (`default_match_mode`/`auto_commit_rule`/`days_of_week`/`starts_on`/
/// `ends_on`) -- same pure-validator pattern as [`validate_template_leg`],
/// called from the PUT route before persisting so an invalid value comes
/// back as a friendly 400 instead of a raw Postgres CHECK-constraint 500
/// from the `journey_templates` table's own `default_match_mode`/
/// `auto_commit_rule` constraints (Task 1's migration).
///
/// `auto_commit_rule = Some("earliest")` is rejected here even though the
/// DB's own CHECK constraint still permits it: per this plan's Judgment
/// Call 2, `'earliest'` is schema-legal but implementation-unreachable --
/// no code path ever acts on it, the sweep always uses nearest-to-now
/// regardless. Accepting it via the API would be a client-facing lie (set
/// it, read it back, but it's silently never honored), so only `None` and
/// `Some("nearest_to_now")` are valid going forward. The migration's CHECK
/// constraint itself deliberately stays as-is, permitting `'earliest'` at
/// the schema level as the plan's own reserved-value marker -- only this
/// API-level validator is tightened.
///
/// `days_of_week`, when `Some`, must be in `1..=127` -- the full range of
/// non-empty Mon-Sun bitmask combinations; `None` means "not recurring"
/// and is always accepted. `starts_on`/`ends_on`, when both `Some`, must
/// satisfy `starts_on <= ends_on` -- a template whose window starts after
/// it ends would silently never fire.
pub fn validate_template_recurrence(
    default_match_mode: &str,
    auto_commit_rule: Option<&str>,
    days_of_week: Option<i16>,
    starts_on: Option<NaiveDate>,
    ends_on: Option<NaiveDate>,
) -> Result<(), String> {
    if default_match_mode != "manual" && default_match_mode != "auto" {
        return Err("defaultMatchMode must be either \"manual\" or \"auto\".".to_string());
    }
    if let Some(rule) = auto_commit_rule
        && rule != "nearest_to_now"
    {
        return Err("autoCommitRule must be \"nearest_to_now\", or left unset.".to_string());
    }
    if let Some(days) = days_of_week
        && !(1..=127).contains(&days)
    {
        return Err(
            "daysOfWeek must select at least one day and no more than all seven.".to_string(),
        );
    }
    if let (Some(starts_on), Some(ends_on)) = (starts_on, ends_on)
        && starts_on > ends_on
    {
        return Err("startsOn must be on or before endsOn.".to_string());
    }
    Ok(())
}

/// A template leg's writable fields, already validated/CRS-normalized by
/// the caller (route layer for `manual` mode via [`validate_template_leg`];
/// the promote-from-journey route handler for `fromJourney` mode, which
/// copies a source journey leg's own fields verbatim with no re-validation
/// -- see Task 3's `post_journey_template`). Shared by [`create_template`]
/// and [`replace_template`].
pub struct TemplateLegInput {
    pub origin_crs: Option<String>,
    pub destination_crs: Option<String>,
    pub depart_after: Option<NaiveTime>,
    pub depart_before: Option<NaiveTime>,
    pub arrive_after: Option<NaiveTime>,
    pub arrive_before: Option<NaiveTime>,
}

pub(crate) async fn insert_template_leg(
    pool: &mut sqlx::PgConnection,
    template_id: i64,
    leg_order: i32,
    leg: &TemplateLegInput,
) -> anyhow::Result<i64> {
    let (id,): (i64,) = sqlx::query_as(
        "INSERT INTO journey_template_legs \
            (template_id, leg_order, origin_crs, destination_crs, \
             depart_after, depart_before, arrive_after, arrive_before) \
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8) \
         RETURNING id",
    )
    .bind(template_id)
    .bind(leg_order)
    .bind(&leg.origin_crs)
    .bind(&leg.destination_crs)
    .bind(leg.depart_after)
    .bind(leg.depart_before)
    .bind(leg.arrive_after)
    .bind(leg.arrive_before)
    .fetch_one(&mut *pool)
    .await?;
    Ok(id)
}

/// Creates a new template with `legs.len()` legs (`leg_order` 1-based,
/// assignment order), in one transaction -- all legs land or none do. It
/// refuses with [`crate::data::quota::Exceeded::Templates`] (as the error's
/// source) when the user already owns [`MAX_JOURNEY_TEMPLATES_PER_USER`],
/// counting under their template quota lock so concurrent creates cannot
/// all pass it. The
/// ROUTE layer is responsible for having already validated every leg
/// (`validate_template_leg` for a `manual`-mode request; the
/// promote-from-journey path validates nothing here, since a source
/// journey's own legs were already validated when THAT journey was
/// created -- see Task 3). `legs` must be non-empty -- the route rejects
/// an empty array with 400 before this is ever called (see Task 3's own
/// validation step), so [`materialize_template`] can safely assume every
/// stored template has at least one leg.
pub async fn create_template(
    pool: &PgPool,
    user_id: &str,
    custom_name: Option<&str>,
    legs: &[TemplateLegInput],
) -> anyhow::Result<i64> {
    let mut tx = pool.begin().await?;
    let template_id = create_template_on(&mut tx, user_id, custom_name, legs).await?;
    tx.commit().await?;
    Ok(template_id)
}

/// [`create_template`] on the caller's transaction, which must have written
/// nothing but an `Idempotency-Key` yet (the quota lock comes first).
#[expect(
    clippy::cast_possible_truncation,
    clippy::cast_possible_wrap,
    reason = "a template has a handful of legs"
)]
pub async fn create_template_on(
    tx: &mut sqlx::PgConnection,
    user_id: &str,
    custom_name: Option<&str>,
    legs: &[TemplateLegInput],
) -> anyhow::Result<i64> {
    crate::data::quota::lock(&mut *tx, crate::data::quota::Kind::Templates, user_id).await?;
    let owned: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM journey_templates WHERE user_id = $1")
            .bind(user_id)
            .fetch_one(&mut *tx)
            .await?;
    if owned >= MAX_JOURNEY_TEMPLATES_PER_USER {
        return Err(crate::data::quota::Exceeded::Templates.into());
    }
    let (template_id,): (i64,) = sqlx::query_as(
        "INSERT INTO journey_templates (user_id, custom_name) VALUES ($1, $2) RETURNING id",
    )
    .bind(user_id)
    .bind(custom_name)
    .fetch_one(&mut *tx)
    .await?;
    for (index, leg) in legs.iter().enumerate() {
        insert_template_leg(&mut *tx, template_id, (index + 1) as i32, leg).await?;
    }
    Ok(template_id)
}

/// Ownership-scoped, folds `user_id` directly into the `WHERE` — same
/// convention as every other ownership check in this codebase.
/// `Ok(None)` for "no such template, or not this caller's" (route maps to
/// 404, never 403).
pub async fn get_owned_template<'c, E>(
    executor: E,
    template_id: i64,
    user_id: &str,
) -> anyhow::Result<Option<JourneyTemplateRow>>
where
    E: sqlx::PgExecutor<'c>,
{
    let row = sqlx::query_as::<_, JourneyTemplateRow>(
        "SELECT jt.id, jt.public_id, jt.user_id, jt.custom_name, jt.days_of_week, jt.active, \
                jt.starts_on, \
                jt.ends_on, jt.default_match_mode, jt.auto_commit_rule, jt.created_at, \
                jt.updated_at, jt.origin_crs, so.name AS origin_name, jt.destination_crs, \
                sd.name AS destination_name, jt.target_kind, jt.target_time, \
                jt.target_day_offset, jt.plan_options, jt.usual_itinerary, jt.paired_template_id, \
                (SELECT p.public_id FROM journey_templates p WHERE p.id = jt.paired_template_id) \
                    AS paired_template_public_id, \
                jt.station_buffer_minutes, jt.skip_bank_holidays, jt.paused_until \
         FROM journey_templates jt \
         LEFT JOIN stations so ON so.crs = UPPER(jt.origin_crs)::bpchar \
         LEFT JOIN stations sd ON sd.crs = UPPER(jt.destination_crs)::bpchar \
         WHERE jt.id = $1 AND jt.user_id = $2",
    )
    .bind(template_id)
    .bind(user_id)
    .fetch_optional(executor)
    .await?;
    Ok(row)
}

/// The template's own legs (not a weekday's variant legs, R3), `leg_order`
/// ascending, with resolved station names. Deliberately NOT ownership-scoped on its own -- same reasoning
/// as `journeys::list_legs_for_journey`'s own doc comment: every real
/// caller (the detail route, `materialize_template` below) already
/// confirmed ownership one call earlier via [`get_owned_template`].
pub async fn list_template_legs<'c, E>(
    executor: E,
    template_id: i64,
) -> anyhow::Result<Vec<JourneyTemplateLegWithNamesRow>>
where
    E: sqlx::PgExecutor<'c>,
{
    let rows = sqlx::query_as::<_, JourneyTemplateLegWithNamesRow>(
        "SELECT jtl.id, jtl.template_id, jtl.leg_order, jtl.origin_crs, so.name AS origin_name, \
                jtl.destination_crs, sd.name AS destination_name, \
                jtl.depart_after, jtl.depart_before, jtl.arrive_after, jtl.arrive_before \
         FROM journey_template_legs jtl \
         LEFT JOIN stations so ON so.crs = UPPER(jtl.origin_crs)::bpchar \
         LEFT JOIN stations sd ON sd.crs = UPPER(jtl.destination_crs)::bpchar \
         WHERE jtl.template_id = $1 AND jtl.variant_weekday IS NULL ORDER BY jtl.leg_order",
    )
    .bind(template_id)
    .fetch_all(executor)
    .await?;
    Ok(rows)
}

/// The legs a journey of the template on `service_date` is made from: that
/// ISO weekday's variant legs when it has a different time that day (R3,
/// `data::day_overrides`), else the template's own, as the notifier's mint
/// reads them (`ds_store::recurrence::leg_variant_sql`). Numbered from 1.
/// Not ownership-scoped, as [`list_template_legs`].
pub async fn list_template_legs_for_date<'c, E>(
    executor: E,
    template_id: i64,
    service_date: NaiveDate,
) -> anyhow::Result<Vec<JourneyTemplateLegWithNamesRow>>
where
    E: sqlx::PgExecutor<'c>,
{
    let rows = sqlx::query_as::<_, JourneyTemplateLegWithNamesRow>(&format!(
        "SELECT jtl.id, jtl.template_id, \
                (ROW_NUMBER() OVER (ORDER BY jtl.leg_order))::int AS leg_order, \
                jtl.origin_crs, so.name AS origin_name, \
                jtl.destination_crs, sd.name AS destination_name, \
                jtl.depart_after, jtl.depart_before, jtl.arrive_after, jtl.arrive_before \
         FROM journey_template_legs jtl \
         LEFT JOIN stations so ON so.crs = UPPER(jtl.origin_crs)::bpchar \
         LEFT JOIN stations sd ON sd.crs = UPPER(jtl.destination_crs)::bpchar \
         WHERE jtl.template_id = $1 \
           AND jtl.variant_weekday IS NOT DISTINCT FROM {} \
         ORDER BY jtl.leg_order",
        ds_store::recurrence::leg_variant_sql("$1", "$2::date")
    ))
    .bind(template_id)
    .bind(service_date)
    .fetch_all(executor)
    .await?;
    Ok(rows)
}

/// SQL: when template `jt` was last used, for the list's order (most
/// recently used first): the newest journey made from it ("Run now", "Add
/// a date" or an occurrence), else when it was made.
const LAST_USED_SQL: &str = "GREATEST(jt.created_at, \
     (SELECT MAX(lu.created_at) FROM journeys lu WHERE lu.source_template_id = jt.id))";

/// Most recently used template first ([`LAST_USED_SQL`]), capped at
/// `train_tracking::MINE_LIST_LIMIT` -- same cap `journeys::JourneyListItem`
/// already shares. Each row is summarized by its first leg's origin and
/// last leg's destination (`MIN`/`MAX` on `leg_order`, joined back to the
/// leg rows that own those extremes) -- a template with zero legs (should
/// never happen given `create_template`'s own non-empty-legs invariant,
/// but defensively possible if a row is ever hand-edited) renders with
/// `leg_count = 0` and every origin/destination field `NULL`, not an error.
#[expect(clippy::too_many_lines, reason = "one query and its row mapping")]
pub async fn list_templates_for_user(
    pool: &PgPool,
    user_id: &str,
    now: DateTime<Utc>,
) -> anyhow::Result<Vec<JourneyTemplateListItem>> {
    let today = crate::data::regular_journeys::london_date(now);
    let rows = sqlx::query_as::<_, JourneyTemplateListRow>(&format!(
        "SELECT jt.id, jt.public_id, jt.custom_name, jt.created_at, jt.active, \
                jt.days_of_week, \
                jt.default_match_mode, jt.starts_on, jt.ends_on, \
                jt.origin_crs, sto.name AS origin_name, jt.destination_crs, \
                std.name AS destination_name, jt.target_kind, jt.target_time, \
                jt.target_day_offset, jt.paired_template_id, \
                (SELECT p.public_id FROM journey_templates p WHERE p.id = jt.paired_template_id) \
                    AS paired_template_public_id, \
                COALESCE(leg_counts.leg_count, 0) AS leg_count, \
                COALESCE(leg_counts.open_legs, 0) > 0 AS has_open_legs, \
                first_leg.origin_crs AS first_origin_crs, so.name AS first_origin_name, \
                last_leg.destination_crs AS last_destination_crs, sd.name AS last_destination_name, \
                ARRAY( \
                    SELECT s.service_date FROM journey_template_skipped_dates s \
                    WHERE s.template_id = jt.id AND s.service_date >= $3 \
                    ORDER BY s.service_date \
                ) AS skipped_dates, \
                jt.skip_bank_holidays, jt.paused_until, jt.recurrence_kind, jt.interval_weeks, \
                jt.anchor_week, \
                ARRAY(SELECT e.service_date FROM journey_template_extra_dates e \
                      WHERE e.template_id = jt.id AND e.service_date >= $3 \
                      ORDER BY e.service_date) AS extra_dates \
         FROM journey_templates jt \
         LEFT JOIN ( \
             SELECT template_id, COUNT(*) AS leg_count, \
                    COUNT(*) FILTER ( \
                        WHERE depart_after IS NULL AND depart_before IS NULL \
                          AND arrive_after IS NULL AND arrive_before IS NULL \
                    ) AS open_legs, \
                    MIN(leg_order) AS min_order, MAX(leg_order) AS max_order \
             FROM journey_template_legs WHERE variant_weekday IS NULL GROUP BY template_id \
         ) leg_counts ON leg_counts.template_id = jt.id \
         LEFT JOIN journey_template_legs first_leg \
             ON first_leg.template_id = jt.id AND first_leg.leg_order = leg_counts.min_order \
            AND first_leg.variant_weekday IS NULL \
         LEFT JOIN journey_template_legs last_leg \
             ON last_leg.template_id = jt.id AND last_leg.leg_order = leg_counts.max_order \
            AND last_leg.variant_weekday IS NULL \
         LEFT JOIN stations so ON so.crs = UPPER(first_leg.origin_crs)::bpchar \
         LEFT JOIN stations sd ON sd.crs = UPPER(last_leg.destination_crs)::bpchar \
         LEFT JOIN stations sto ON sto.crs = UPPER(jt.origin_crs)::bpchar \
         LEFT JOIN stations std ON std.crs = UPPER(jt.destination_crs)::bpchar \
         WHERE jt.user_id = $1 \
         ORDER BY {LAST_USED_SQL} DESC, jt.created_at DESC \
         LIMIT $2",
    ))
    .bind(user_id)
    .bind(crate::data::train_tracking::MINE_LIST_LIMIT)
    .bind(today)
    .fetch_all(pool)
    .await?;
    let ids: Vec<i64> = rows.iter().map(|row| row.id).collect();
    let mut dates = {
        let mut conn = pool.acquire().await?;
        crate::data::regular_journeys::template_dates(&mut conn, &ids, now).await?
    };
    let mut overrides = crate::data::day_overrides::load(pool, &ids).await?;
    Ok(rows
        .into_iter()
        .map(|row| {
            let dates = dates.remove(&row.id).unwrap_or_default();
            JourneyTemplateListItem {
                next_date: dates.next_date,
                next_skips: dates.next_skips,
                upcoming_dates: dates.upcoming,
                paused_until: row.paused_until,
                recurrence_kind: row.recurrence_kind,
                interval_weeks: row.interval_weeks,
                anchor_week: row.anchor_week,
                extra_dates: row.extra_dates,
                day_overrides: overrides
                    .remove(&row.id)
                    .unwrap_or_default()
                    .into_iter()
                    .map(Into::into)
                    .collect(),
                skip_bank_holidays: row.skip_bank_holidays,
                target: row
                    .target_kind
                    .clone()
                    .zip(row.target_time)
                    .map(
                        |(kind, time)| crate::data::regular_journeys::TemplateTarget {
                            kind,
                            time,
                            day_offset: row.target_day_offset,
                        },
                    ),
                next_run_on: dates.next_run_on,
                id: row.id,
                public_id: row.public_id,
                custom_name: row.custom_name,
                created_at: row.created_at,
                leg_count: row.leg_count,
                first_origin_crs: row.first_origin_crs,
                first_origin_name: row.first_origin_name,
                last_destination_crs: row.last_destination_crs,
                last_destination_name: row.last_destination_name,
                active: row.active,
                days_of_week: row.days_of_week,
                default_match_mode: row.default_match_mode,
                has_open_legs: row.has_open_legs,
                origin_crs: row.origin_crs,
                origin_name: row.origin_name,
                destination_crs: row.destination_crs,
                destination_name: row.destination_name,
                paired_template_id: row.paired_template_id,
                paired_template_public_id: row.paired_template_public_id,
                starts_on: row.starts_on,
                ends_on: row.ends_on,
                skipped_dates: row.skipped_dates,
            }
        })
        .collect())
}

/// The London-local booked departure of each train leg of journey
/// `journey_id` from that leg's own origin, by leg id: the timetable's
/// public (else working) time there (`travel_order::scheduled_departure_sql`),
/// else the subscription's pinned departure when the leg boards where the
/// pin does. A leg with no train, or whose time isn't known, is absent.
/// Promoting a journey to a template turns these into departure windows
/// ([`window_around_departure`]), so a leg made by tracking a train or
/// saving a plan doesn't become a leg with no time.
pub async fn booked_departures_for_journey(
    pool: &PgPool,
    journey_id: i64,
) -> anyhow::Result<std::collections::HashMap<i64, NaiveTime>> {
    let rows: Vec<(i64, Option<DateTime<Utc>>)> = sqlx::query_as(BOOKED_DEPARTURES_SQL.as_str())
        .bind(journey_id)
        .fetch_all(pool)
        .await?;
    Ok(rows
        .into_iter()
        .filter_map(|(leg_id, departs)| departs.map(|at| (leg_id, common::zone::london_time(at))))
        .collect())
}

/// [`booked_departures_for_journey`]'s query.
static BOOKED_DEPARTURES_SQL: std::sync::LazyLock<String> = std::sync::LazyLock::new(|| {
    use crate::data::journeys::{LegEnd, leg_crs_sql};
    let origin = leg_crs_sql(LegEnd::Origin, "jl", "ts", "tr");
    let timetabled = crate::data::travel_order::scheduled_departure_sql(
        "tr.train_uid",
        "tr.service_date",
        &origin,
    );
    format!(
        "SELECT jl.id, COALESCE({timetabled}, \
                CASE WHEN UPPER({origin}) = UPPER(COALESCE(ts.pin_origin_crs, tr.origin_crs)) \
                     THEN COALESCE(ts.pin_scheduled_departure, tr.scheduled_departure) END) \
         FROM journey_legs jl \
         JOIN train_subscriptions ts ON ts.id = jl.train_subscription_id \
         JOIN trains tr ON tr.id = ts.trains_id \
         WHERE jl.journey_id = $1"
    )
});

/// Full-resource replace: updates `custom_name`, the six recurrence
/// fields, and wholesale replaces every leg, ownership-scoped, one
/// transaction. `Ok(false)` for "no such template, or not this caller's"
/// (route maps to 404) -- checked via the `UPDATE ... WHERE id = $1 AND
/// user_id = $2` itself, same fold-ownership-into-the-write convention as
/// `journeys::set_leg_train_subscription`. `legs` must be non-empty --
/// same route-level guard as [`create_template`]'s own contract.
/// `default_match_mode`/`auto_commit_rule` must already have passed
/// [`validate_template_recurrence`] -- this function trusts its caller and
/// otherwise relies on the table's own CHECK constraints (Task 1's
/// migration) as a last-resort guard.
///
/// A paired template's `days_of_week`, `starts_on`, `ends_on` and (when
/// given) `skip_bank_holidays` are written to its pair too, in the same
/// transaction, with both rows locked first in id order.
#[expect(
    clippy::cast_possible_truncation,
    clippy::cast_possible_wrap,
    clippy::too_many_arguments,
    reason = "each argument is an independent input from the single caller; a struct would only wrap them; a template has a handful of legs"
)]
pub async fn replace_template(
    pool: &PgPool,
    template_id: i64,
    user_id: &str,
    custom_name: Option<&str>,
    legs: &[TemplateLegInput],
    days_of_week: Option<i16>,
    active: bool,
    starts_on: Option<NaiveDate>,
    ends_on: Option<NaiveDate>,
    default_match_mode: &str,
    auto_commit_rule: Option<&str>,
    target: &TargetUpdate,
) -> anyhow::Result<bool> {
    let mut tx = pool.begin().await?;
    // The template and its pair, locked in id order, as pause and skip
    // lock them: the recurrence below is written to both.
    let locked =
        crate::data::regular_journeys::lock_with_pair(&mut tx, template_id, user_id).await?;
    if locked.is_empty() {
        tx.rollback().await?;
        return Ok(false);
    }
    // Each target field is optional and an absent one keeps its value
    // (regular journeys design §4.2): a client from before targets
    // existed must not wipe one out.
    let result = sqlx::query(
        "UPDATE journey_templates SET custom_name = $1, days_of_week = $2, active = $3, \
                starts_on = $4, ends_on = $5, default_match_mode = $6, auto_commit_rule = $7, \
                origin_crs = COALESCE($10, origin_crs), \
                destination_crs = COALESCE($11, destination_crs), \
                target_kind = COALESCE($12, target_kind), \
                target_time = COALESCE($13, target_time), \
                target_day_offset = COALESCE($14, target_day_offset), \
                plan_options = COALESCE($15, plan_options), \
                usual_itinerary = COALESCE($16, usual_itinerary), \
                station_buffer_minutes = CASE WHEN $17 THEN $18 ELSE station_buffer_minutes END, \
                skip_bank_holidays = COALESCE($19, skip_bank_holidays), \
                updated_at = NOW() \
         WHERE id = $8 AND user_id = $9",
    )
    .bind(custom_name)
    .bind(days_of_week)
    .bind(active)
    .bind(starts_on)
    .bind(ends_on)
    .bind(default_match_mode)
    .bind(auto_commit_rule)
    .bind(template_id)
    .bind(user_id)
    .bind(target.origin_crs.as_deref())
    .bind(target.destination_crs.as_deref())
    .bind(target.target.as_ref().map(|t| t.kind.as_str()))
    .bind(target.target.as_ref().map(|t| t.time))
    .bind(target.target.as_ref().map(|t| t.day_offset))
    .bind(target.plan_options.as_ref().map(sqlx::types::Json))
    .bind(target.usual_itinerary.as_ref().map(sqlx::types::Json))
    .bind(target.station_buffer_minutes.is_some())
    .bind(target.station_buffer_minutes.flatten())
    .bind(target.skip_bank_holidays)
    .execute(&mut *tx)
    .await?;
    if result.rows_affected() == 0 {
        // Not owned/doesn't exist -- roll back (no leg mutation happened
        // yet) and report "not found" to the route.
        tx.rollback().await?;
        return Ok(false);
    }

    // Decision 2 of the scheduling options: a pair shares its recurrence,
    // so an edit to one direction's days, dates or bank holiday switch is
    // the return's too. Unlinking the pair is how they come to differ.
    sqlx::query(
        "UPDATE journey_templates SET days_of_week = $2, starts_on = $3, ends_on = $4, \
                skip_bank_holidays = COALESCE($5, skip_bank_holidays), updated_at = NOW() \
         WHERE id = ANY($1) AND id <> $6",
    )
    .bind(&locked)
    .bind(days_of_week)
    .bind(starts_on)
    .bind(ends_on)
    .bind(target.skip_bank_holidays)
    .bind(template_id)
    .execute(&mut *tx)
    .await?;
    if let Some(pattern) = &target.pattern {
        crate::data::recurrence_pattern::store(&mut tx, &locked, pattern).await?;
    }

    // The template's own legs; a weekday's variant legs (R3) are its
    // override's, rewritten only when the overrides are.
    sqlx::query(
        "DELETE FROM journey_template_legs WHERE template_id = $1 AND variant_weekday IS NULL",
    )
    .bind(template_id)
    .execute(&mut *tx)
    .await?;
    for (index, leg) in legs.iter().enumerate() {
        insert_template_leg(&mut tx, template_id, (index + 1) as i32, leg).await?;
    }
    if let Some(overrides) = &target.day_overrides {
        crate::data::day_overrides::store(&mut tx, template_id, overrides).await?;
    }
    tx.commit().await?;
    Ok(true)
}

/// The regular-journey fields of a `PUT /JourneyTemplates/{id}`, each
/// `None` to keep the stored value. Validated by the route.
#[derive(Debug, Default)]
pub struct TargetUpdate {
    pub origin_crs: Option<String>,
    pub destination_crs: Option<String>,
    pub target: Option<crate::data::regular_journeys::TemplateTarget>,
    pub plan_options: Option<crate::data::regular_journeys::PlanOptions>,
    pub usual_itinerary: Option<crate::data::regular_journeys::UsualItinerary>,
    /// `Some(None)` clears the station buffer.
    pub station_buffer_minutes: Option<Option<i16>>,
    /// Whether it skips its owner's bank holidays (phase 5).
    pub skip_bank_holidays: Option<bool>,
    /// The recurrence pattern (R2), written to both of a pair; `None`
    /// keeps it.
    pub pattern: Option<crate::data::recurrence_pattern::Pattern>,
    /// A different time on some days (R3), this template only, validated;
    /// `None` keeps them, an empty list clears them.
    pub day_overrides: Option<Vec<crate::data::day_overrides::DayOverrideRequest>>,
}

/// Deletes a template the caller owns. Cascades into
/// `journey_template_legs` (`ON DELETE CASCADE`, Task 1); every
/// `journeys` row this template ever produced survives untouched, losing
/// only its `source_template_id` (`ON DELETE SET NULL`, same table). `true`
/// if a row was deleted, `false` for "no such template, or not this
/// caller's" (404, never 403).
pub async fn delete_template(
    pool: &PgPool,
    template_id: i64,
    user_id: &str,
) -> anyhow::Result<bool> {
    let mut tx = pool.begin().await?;
    // Its pair too, whose link to it the delete clears: two deletes of a
    // pair's halves, or a delete and a pause, take them in the same order.
    crate::data::regular_journeys::lock_with_pair(&mut tx, template_id, user_id).await?;
    let result = sqlx::query("DELETE FROM journey_templates WHERE id = $1 AND user_id = $2")
        .bind(template_id)
        .bind(user_id)
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    Ok(result.rows_affected() > 0)
}

/// The result of one successful materialization -- the new `journeys.id`
/// plus every `journey_legs.id` it produced, `leg_order` ascending (same
/// order the template's own legs were read in).
pub struct MaterializedJourney {
    pub journey_id: i64,
    pub leg_ids: Vec<i64>,
}

/// Stamps a new `journeys` row (plus one `journey_legs` row per template
/// leg) from `template_id`'s current shape, dated `service_date`. This is
/// the design doc's §3.2 per-template materialization logic, called
/// synchronously by Task 3's `POST /JourneyTemplates/{id}/materialize`
/// route with no scheduler involved -- Phase C's automated sweep (not this
/// plan) will call this SAME function once it exists, passing the due
/// template's own `user_id` instead of an authenticated caller's (see this
/// plan's closing section).
///
/// Every leg is minted `match_mode = 'unmatched'`, `train_subscription_id
/// = NULL`, `service_date = service_date` (the caller's target date, not
/// "today" -- there is no implicit "today" default anywhere in this
/// function, matching this codebase's established "every leg-creation
/// wire type requires an explicit `service_date`" convention). The
/// template's own `default_match_mode`/`auto_commit_rule` are READ (via
/// [`get_owned_template`]) but never inspected for this decision -- Phase
/// B's materialization is unconditionally manual-pick, regardless of what
/// those columns say (see this plan's Non-goals).
///
/// Deliberately carries NO idempotency guard against calling this twice
/// for the same `(template_id, service_date)` -- see this plan's Judgment
/// Call 7: that guard belongs to Phase C's sweep query, not to this
/// function, since a Phase-B human deliberately re-clicking "Run now" for
/// the same date (e.g. to top up a second occurrence) is a legitimate,
/// supported case here.
///
/// `Ok(None)` for "no such template, or not this caller's" (route maps to
/// 404). All-or-nothing inside one transaction: a multi-leg template
/// either fully materializes or the whole attempt is rolled back -- an
/// incomplete journey missing some of its legs would violate every other
/// reader's assumption that a journey's legs are exactly what its owner
/// asked for.
pub async fn materialize_template(
    pool: &PgPool,
    template_id: i64,
    user_id: &str,
    service_date: NaiveDate,
) -> anyhow::Result<Option<MaterializedJourney>> {
    let mut tx = pool.begin().await?;

    // Before the template: the journey's insert needs the user's row, and
    // account deletion holds that row while it deletes the template.
    if !crate::data::account::hold_account(&mut tx, user_id).await? {
        tx.rollback().await?;
        return Ok(None);
    }

    // 2026-09 Signal Box Audit Low finding, closed here for `delete_template`
    // racing a concurrent read: row-lock the template FIRST, before this
    // function ever reads the template's own fields or its legs.
    //
    // 2026-09 security/bug review (Repeater Signal) Medium finding M12
    // widens that same fix: this lock used to be acquired AFTER
    // `get_owned_template`/`list_template_legs` had already run (against
    // `pool` directly, outside any transaction, further up this
    // function) -- a TOCTOU gap the earlier fix's own row lock never
    // actually closed, since the data it was meant to protect had already
    // been read before the lock existed. A concurrent `replace_template`
    // (which both renames the template AND wholesale-replaces its legs)
    // landing in that window meant this function could still silently
    // materialize the template's OLD name/legs, mismatched against
    // whatever the replace just committed -- not a crash, but a real lost-
    // update: the minted journey would reflect neither the pre- nor the
    // post-replace state consistently. Acquiring the lock before ANY read
    // closes that too: `replace_template`'s own `UPDATE journey_templates
    // ... WHERE id = $1` needs this exact same row lock before it can touch
    // the template OR its legs, so it now either lands before this lock is
    // taken (whatever we read next is its post-replace result) or blocks
    // until this transaction commits or rolls back (whatever we read next
    // is still its pre-replace result, but a CONSISTENT one, not a mix of
    // both). `delete_template`'s own `DELETE` needs the same lock too, so
    // it either lands before this recheck (caught below, clean 404) or
    // blocks the same way (materialization proceeds; the template
    // deletion, which only detaches `journeys.source_template_id` via `ON
    // DELETE SET NULL`, applies afterwards as normal).
    let still_owned: Option<(i64,)> = sqlx::query_as(
        "SELECT id FROM journey_templates WHERE id = $1 AND user_id = $2 FOR UPDATE",
    )
    .bind(template_id)
    .bind(user_id)
    .fetch_optional(&mut *tx)
    .await?;
    if still_owned.is_none() {
        tx.rollback().await?;
        return Ok(None);
    }

    // Both reads run on `tx` (DB2-15): on the pool they borrowed two more
    // connections while this one sat holding the row lock, and read outside
    // the lock's transaction.
    let Some(template) = get_owned_template(&mut *tx, template_id, user_id).await? else {
        // Unreachable in practice given the lock just taken above (the row
        // cannot have vanished between that lock and this plain read on
        // the same still-open transaction's guarantee), but kept as a
        // defensive fallback to the same clean 404 rather than an unwrap.
        tx.rollback().await?;
        return Ok(None);
    };
    let legs = list_template_legs_for_date(&mut *tx, template_id, service_date).await?;
    // Invariant from create_template/replace_template: a stored template
    // always has >=1 leg. Defensive rather than an unwrap/panic if that's
    // ever violated by a hand-edited row -- report "nothing to
    // materialize" the same way "template not found" reads to the route,
    // rather than minting a zero-leg journeys row nothing else in this
    // codebase expects to see (journeys::delete_leg's own doc comment).
    if legs.is_empty() {
        tx.rollback().await?;
        return Ok(None);
    }

    let (journey_id,): (i64,) = sqlx::query_as(
        "INSERT INTO journeys (user_id, custom_name, source_template_id, station_buffer_minutes) \
         VALUES ($1, $2, $3, $4) RETURNING id",
    )
    .bind(user_id)
    .bind(&template.custom_name)
    .bind(template_id)
    // The occurrence keeps its own copy (regular journeys §5.1): a later
    // change to the template doesn't move a day already made.
    .bind(template.station_buffer_minutes)
    .fetch_one(&mut *tx)
    .await?;

    let mut leg_ids = Vec::with_capacity(legs.len());
    for leg in &legs {
        // `window_searched = TRUE` unconditionally -- 19-pass security/bug
        // review, journeys area, Medium finding 1: a template leg is
        // ALWAYS a search (never a direct pin/known-train pick), even when
        // `validate_template_leg` allowed every one of its four window
        // bounds to stay `None` (a deliberate "any train, any time"
        // search -- that function's own doc comment). Without this column,
        // such a leg was indistinguishable, once matched, from a
        // `pin`/`knownTrain`-mode leg that never had a window at all, and
        // `JourneyLegCard.tsx`'s `hasWindow` gate permanently hid "Change
        // train" for it. See `20260925090000_journey_legs_window_searched.sql`.
        let (leg_id,): (i64,) = sqlx::query_as(
            "INSERT INTO journey_legs \
                (journey_id, leg_order, origin_crs, destination_crs, service_date, \
                 train_subscription_id, match_mode, \
                 depart_after, depart_before, arrive_after, arrive_before, window_searched) \
             VALUES ($1, $2, $3, $4, $5, NULL, 'unmatched', $6, $7, $8, $9, TRUE) \
             RETURNING id",
        )
        .bind(journey_id)
        .bind(leg.leg_order)
        .bind(&leg.origin_crs)
        .bind(&leg.destination_crs)
        .bind(service_date)
        .bind(leg.depart_after)
        .bind(leg.depart_before)
        .bind(leg.arrive_after)
        .bind(leg.arrive_before)
        .fetch_one(&mut *tx)
        .await?;
        leg_ids.push(leg_id);
    }

    // An explicit "Run now" for a date whose occurrence was previously
    // DISCARDED (`journey_template_skipped_dates`, written by
    // `journeys::delete_journey`/`delete_leg` -- see
    // `journeys::record_template_occurrence_skips` for the re-mint bug that
    // tombstone closes) is the user unambiguously asking for that date back,
    // so it clears the tombstone: the recurrence sweep may mint for this
    // date again if this occurrence is later deleted... which would, itself,
    // write a fresh tombstone. Without this, a discarded date would stay
    // permanently un-sweepable even after the user changed their mind.
    sqlx::query(
        "DELETE FROM journey_template_skipped_dates WHERE template_id = $1 AND service_date = $2",
    )
    .bind(template_id)
    .bind(service_date)
    .execute(&mut *tx)
    .await?;
    // Revision 1, the booked plan (mid-journey changes spec §4.3); its legs
    // have no train yet and are refreshed as trains are picked.
    crate::data::journey_revisions::record_plan_change(&mut tx, journey_id, Utc::now()).await?;

    tx.commit().await?;

    Ok(Some(MaterializedJourney {
        journey_id,
        leg_ids,
    }))
}

#[cfg(test)]
mod validate_template_leg_tests {
    use super::*;

    fn time(text: &str) -> NaiveTime {
        text.parse().unwrap()
    }

    #[test]
    fn a_departure_window_reaches_five_minutes_either_side() {
        assert_eq!(
            window_around_departure(time("07:32:00")),
            (time("07:27:00"), time("07:37:00"))
        );
    }

    #[test]
    fn a_departure_window_never_wraps_past_midnight() {
        assert_eq!(
            window_around_departure(time("00:02:00")),
            (time("00:00:00"), time("00:07:00"))
        );
        assert_eq!(
            window_around_departure(time("23:58:00")),
            (time("23:53:00"), time("23:59:59"))
        );
    }

    fn leg_with(
        depart_after: Option<&str>,
        depart_before: Option<&str>,
        arrive_after: Option<&str>,
        arrive_before: Option<&str>,
    ) -> TemplateLegInput {
        TemplateLegInput {
            origin_crs: Some("WAT".to_string()),
            destination_crs: Some("RDG".to_string()),
            depart_after: depart_after.map(time),
            depart_before: depart_before.map(time),
            arrive_after: arrive_after.map(time),
            arrive_before: arrive_before.map(time),
        }
    }

    #[test]
    fn any_one_bound_makes_a_leg_not_fully_open() {
        assert!(leg_is_fully_open(&leg_with(None, None, None, None)));
        assert!(!leg_is_fully_open(&leg_with(
            Some("08:00"),
            None,
            None,
            None
        )));
        assert!(!leg_is_fully_open(&leg_with(
            None,
            Some("08:00"),
            None,
            None
        )));
        assert!(!leg_is_fully_open(&leg_with(
            None,
            None,
            Some("08:00"),
            None
        )));
        assert!(!leg_is_fully_open(&leg_with(
            None,
            None,
            None,
            Some("08:00")
        )));
    }

    #[test]
    fn auto_mode_refuses_a_fully_open_leg_and_manual_does_not() {
        let legs = [
            leg_with(Some("08:00"), None, None, None),
            leg_with(None, None, None, None),
        ];
        assert_eq!(
            validate_auto_mode_legs("auto", &legs),
            Err(AUTO_NEEDS_TIMES_MESSAGE.to_string())
        );
        assert_eq!(validate_auto_mode_legs("manual", &legs), Ok(()));
        assert_eq!(validate_auto_mode_legs("auto", &legs[..1]), Ok(()));
    }

    #[test]
    fn a_well_formed_leg_is_accepted() {
        assert!(
            validate_template_leg("WAT", "RDG", &TimeWindow::default(), &TimeWindow::default())
                .is_ok()
        );
    }

    #[test]
    fn a_short_origin_code_is_rejected() {
        assert!(
            validate_template_leg("W", "RDG", &TimeWindow::default(), &TimeWindow::default())
                .is_err()
        );
    }

    #[test]
    fn a_short_destination_code_is_rejected() {
        assert!(
            validate_template_leg("WAT", "R", &TimeWindow::default(), &TimeWindow::default())
                .is_err()
        );
    }

    #[test]
    // 2026-09 Signal Box Audit Low finding regression: same byte-length
    // (not character-count) bug `journeys::validate_window_leg` had --
    // "€" (U+20AC) is exactly 3 UTF-8 bytes but one character, the exact
    // shape of value a `.len() != 3` check would wrongly accept.
    fn a_three_byte_non_ascii_character_is_rejected() {
        assert!(
            validate_template_leg("€", "RDG", &TimeWindow::default(), &TimeWindow::default())
                .is_err()
        );
    }

    #[test]
    fn no_window_bound_is_required_unlike_validate_window_leg() {
        // Judgment Call 2 -- deliberately no "at least one bound set"
        // check here; this test exists to keep that decision from
        // silently regressing if someone copies validate_window_leg's
        // body in later.
        assert!(
            validate_template_leg("WAT", "RDG", &TimeWindow::default(), &TimeWindow::default())
                .is_ok()
        );
    }

    #[test]
    // M12 regression (2026-09 security/bug review, Repeater Signal): the
    // one check this function WAS missing relative to
    // `journeys::validate_window_leg` -- a backwards window must still be
    // rejected here, even though "at least one bound set" deliberately
    // isn't (previous test).
    fn a_backwards_depart_window_is_rejected() {
        let backwards = TimeWindow {
            after: Some("18:00:00".parse().unwrap()),
            before: Some("08:00:00".parse().unwrap()),
        };
        let err = validate_template_leg("WAT", "RDG", &backwards, &TimeWindow::default())
            .expect_err("after later than before must be rejected");
        assert_ne!(err, "");
    }

    #[test]
    fn a_backwards_arrive_window_is_rejected() {
        let backwards = TimeWindow {
            after: Some("18:00:00".parse().unwrap()),
            before: Some("08:00:00".parse().unwrap()),
        };
        let err = validate_template_leg("WAT", "RDG", &TimeWindow::default(), &backwards)
            .expect_err("after later than before must be rejected");
        assert_ne!(err, "");
    }

    #[test]
    fn a_forward_window_with_both_bounds_set_is_accepted() {
        let forward = TimeWindow {
            after: Some("08:00:00".parse().unwrap()),
            before: Some("18:00:00".parse().unwrap()),
        };
        assert!(validate_template_leg("WAT", "RDG", &forward, &forward).is_ok());
    }

    #[test]
    fn validation_messages_carry_no_internal_field_names() {
        let message =
            validate_template_leg("W", "RDG", &TimeWindow::default(), &TimeWindow::default())
                .unwrap_err();
        assert_ne!(message, "");
        assert!(
            !message.contains('_'),
            "user-facing copy leaked an identifier: {message}"
        );
    }
}

#[cfg(test)]
mod validate_leg_count_tests {
    use super::*;

    #[test]
    fn a_leg_count_at_exactly_the_cap_is_accepted() {
        assert!(validate_leg_count(MAX_LEGS_PER_TEMPLATE).is_ok());
    }

    #[test]
    fn a_leg_count_one_over_the_cap_is_rejected() {
        let err = validate_leg_count(MAX_LEGS_PER_TEMPLATE + 1)
            .expect_err("an over-cap leg count must be rejected");
        assert!(
            err.contains(&MAX_LEGS_PER_TEMPLATE.to_string()),
            "error message should name the cap: {err}"
        );
    }

    #[test]
    fn a_single_leg_is_accepted() {
        assert!(validate_leg_count(1).is_ok());
    }
}

#[cfg(test)]
mod validate_template_recurrence_tests {
    use super::*;

    #[test]
    fn manual_mode_with_no_auto_commit_rule_is_accepted() {
        assert!(validate_template_recurrence("manual", None, None, None, None).is_ok());
    }

    #[test]
    fn auto_mode_with_nearest_to_now_is_accepted() {
        assert!(
            validate_template_recurrence("auto", Some("nearest_to_now"), None, None, None).is_ok()
        );
    }

    #[test]
    fn auto_mode_with_earliest_is_now_rejected() {
        // Final-review Finding 3.1 -- 'earliest' is schema-legal (the DB's
        // own CHECK constraint still allows it, deliberately, as a
        // reserved marker) but implementation-unreachable: no code path
        // ever acts on it, so the API-level validator must reject it.
        assert!(validate_template_recurrence("auto", Some("earliest"), None, None, None).is_err());
    }

    #[test]
    fn an_unrecognized_default_match_mode_is_rejected() {
        assert!(validate_template_recurrence("sometimes", None, None, None, None).is_err());
    }

    #[test]
    fn an_unrecognized_auto_commit_rule_is_rejected() {
        assert!(validate_template_recurrence("auto", Some("whenever"), None, None, None).is_err());
    }

    #[test]
    fn days_of_week_out_of_range_is_rejected() {
        for days in [-1_i16, 0, 128] {
            assert!(
                validate_template_recurrence("manual", None, Some(days), None, None).is_err(),
                "daysOfWeek = {days} must be rejected"
            );
        }
    }

    #[test]
    fn days_of_week_in_range_is_accepted() {
        for days in [1_i16, 64, 127] {
            assert!(
                validate_template_recurrence("manual", None, Some(days), None, None).is_ok(),
                "daysOfWeek = {days} must be accepted"
            );
        }
    }

    #[test]
    fn days_of_week_none_is_accepted() {
        assert!(validate_template_recurrence("manual", None, None, None, None).is_ok());
    }

    #[test]
    fn starts_on_after_ends_on_is_rejected() {
        let starts_on: NaiveDate = "2026-12-31".parse().unwrap();
        let ends_on: NaiveDate = "2026-10-01".parse().unwrap();
        assert!(
            validate_template_recurrence("manual", None, None, Some(starts_on), Some(ends_on))
                .is_err()
        );
    }

    #[test]
    fn starts_on_on_or_before_ends_on_is_accepted() {
        let starts_on: NaiveDate = "2026-10-01".parse().unwrap();
        let ends_on: NaiveDate = "2026-12-31".parse().unwrap();
        assert!(
            validate_template_recurrence("manual", None, None, Some(starts_on), Some(ends_on))
                .is_ok()
        );
        assert!(
            validate_template_recurrence("manual", None, None, Some(starts_on), Some(starts_on))
                .is_ok(),
            "equal starts_on/ends_on must be accepted"
        );
    }

    #[test]
    fn either_bound_missing_is_accepted() {
        let some_date: NaiveDate = "2026-10-01".parse().unwrap();
        assert!(validate_template_recurrence("manual", None, None, Some(some_date), None).is_ok());
        assert!(validate_template_recurrence("manual", None, None, None, Some(some_date)).is_ok());
    }
}

#[cfg(test)]
#[expect(
    clippy::items_after_statements,
    reason = "test code: fixtures sit next to their use"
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

    async fn seed_user(pool: &PgPool, user_id: &str) {
        sqlx::query("INSERT INTO users (id, name) VALUES ($1, $2) ON CONFLICT (id) DO NOTHING")
            .bind(user_id)
            .bind(user_id)
            .execute(pool)
            .await
            .expect("seed fixture user");
    }

    /// Same FK-respecting order as `journeys::db_tests::cleanup_user`, plus
    /// this module's own `journey_templates`/`journey_template_legs` rows --
    /// each module needing fixture cleanup keeps its own copy (that file's
    /// own precedent).
    async fn cleanup_user(pool: &PgPool, user_id: &str) {
        sqlx::query(
            "DELETE FROM journey_template_legs WHERE template_id IN \
                (SELECT id FROM journey_templates WHERE user_id = $1)",
        )
        .bind(user_id)
        .execute(pool)
        .await
        .expect("cleanup fixture journey_template_legs");
        sqlx::query("DELETE FROM journey_templates WHERE user_id = $1")
            .bind(user_id)
            .execute(pool)
            .await
            .expect("cleanup fixture journey_templates");
        sqlx::query(
            "DELETE FROM journey_legs WHERE journey_id IN (SELECT id FROM journeys WHERE user_id = $1)",
        )
        .bind(user_id)
        .execute(pool)
        .await
        .expect("cleanup fixture journey_legs");
        sqlx::query("DELETE FROM journeys WHERE user_id = $1")
            .bind(user_id)
            .execute(pool)
            .await
            .expect("cleanup fixture journeys");
        sqlx::query("DELETE FROM train_subscriptions WHERE user_id = $1")
            .bind(user_id)
            .execute(pool)
            .await
            .expect("cleanup fixture tracked_trains");
        sqlx::query("DELETE FROM users WHERE id = $1")
            .bind(user_id)
            .execute(pool)
            .await
            .expect("cleanup fixture user");
    }

    fn fixture_leg(origin_crs: &str, destination_crs: &str) -> TemplateLegInput {
        TemplateLegInput {
            origin_crs: Some(origin_crs.to_string()),
            destination_crs: Some(destination_crs.to_string()),
            depart_after: Some("08:00:00".parse().unwrap()),
            depart_before: None,
            arrive_after: None,
            arrive_before: None,
        }
    }

    #[tokio::test]
    #[ignore = "requires a live database; see this plan's Global Constraints for the \
                DATABASE_URL incantation, then run with `cargo test -p api \
                create_template_creates_a_template_with_ordered_legs -- --ignored --test-threads=1`"]
    async fn create_template_creates_a_template_with_ordered_legs() {
        let pool = connect().await;
        let user_id = "TEST-TEMPLATE-CREATE";
        seed_user(&pool, user_id).await;

        let legs = vec![fixture_leg("WAT", "RDG"), fixture_leg("RDG", "BRI")];
        let template_id = create_template(&pool, user_id, Some("Commute"), &legs)
            .await
            .expect("create template");

        let stored_legs = list_template_legs(&pool, template_id)
            .await
            .expect("list template legs");
        assert_eq!(stored_legs.len(), 2);
        assert_eq!(stored_legs[0].leg_order, 1);
        assert_eq!(stored_legs[0].origin_crs.as_deref(), Some("WAT"));
        assert_eq!(stored_legs[0].destination_crs.as_deref(), Some("RDG"));
        assert_eq!(stored_legs[1].leg_order, 2);
        assert_eq!(stored_legs[1].origin_crs.as_deref(), Some("RDG"));
        assert_eq!(stored_legs[1].destination_crs.as_deref(), Some("BRI"));

        cleanup_user(&pool, user_id).await;
    }

    #[tokio::test]
    #[ignore = "requires a live database: DATABASE_URL"]
    async fn the_list_puts_the_most_recently_used_template_first() {
        let pool = connect().await;
        let user_id = "TEST-TEMPLATE-LAST-USED";
        cleanup_user(&pool, user_id).await;
        seed_user(&pool, user_id).await;
        let legs = vec![fixture_leg("WAT", "RDG")];
        let older = create_template(&pool, user_id, Some("Older"), &legs)
            .await
            .expect("create template");
        let newer = create_template(&pool, user_id, Some("Newer"), &legs)
            .await
            .expect("create template");
        for (id, days) in [(older, 3), (newer, 2)] {
            sqlx::query(
                "UPDATE journey_templates SET created_at = now() - make_interval(days => $2) \
                 WHERE id = $1",
            )
            .bind(id)
            .bind(days)
            .execute(&pool)
            .await
            .expect("age the templates");
        }
        let ids_in_order = |items: Vec<JourneyTemplateListItem>| -> Vec<i64> {
            items.into_iter().map(|item| item.id).collect()
        };
        let now = Utc::now();
        assert_eq!(
            ids_in_order(list_templates_for_user(&pool, user_id, now).await.unwrap()),
            [newer, older]
        );
        // A journey made from the older one today puts it first.
        sqlx::query("INSERT INTO journeys (user_id, source_template_id) VALUES ($1, $2)")
            .bind(user_id)
            .bind(older)
            .execute(&pool)
            .await
            .expect("use the older template");
        assert_eq!(
            ids_in_order(list_templates_for_user(&pool, user_id, now).await.unwrap()),
            [older, newer]
        );
        cleanup_user(&pool, user_id).await;
    }

    #[tokio::test]
    #[ignore = "requires a live database; see this plan's Global Constraints for the \
                DATABASE_URL incantation, then run with `cargo test -p api \
                get_owned_template_a_non_owner_gets_none -- --ignored --test-threads=1`"]
    async fn get_owned_template_a_non_owner_gets_none() {
        let pool = connect().await;
        let owner_id = "TEST-TEMPLATE-OWNER";
        let other_id = "TEST-TEMPLATE-OTHER";
        seed_user(&pool, owner_id).await;
        seed_user(&pool, other_id).await;

        let legs = vec![fixture_leg("WAT", "RDG")];
        let template_id = create_template(&pool, owner_id, None, &legs)
            .await
            .expect("create template");

        let as_other = get_owned_template(&pool, template_id, other_id)
            .await
            .expect("query as non-owner");
        assert!(as_other.is_none());

        let as_owner = get_owned_template(&pool, template_id, owner_id)
            .await
            .expect("query as owner")
            .expect("template exists for owner");
        assert_eq!(as_owner.id, template_id);

        cleanup_user(&pool, owner_id).await;
        cleanup_user(&pool, other_id).await;
    }

    #[tokio::test]
    #[ignore = "requires a live database; see this plan's Global Constraints for the \
                DATABASE_URL incantation, then run with `cargo test -p api \
                replace_template_swaps_the_whole_leg_list -- --ignored --test-threads=1`"]
    async fn replace_template_swaps_the_whole_leg_list() {
        let pool = connect().await;
        let user_id = "TEST-TEMPLATE-REPLACE";
        seed_user(&pool, user_id).await;

        let legs = vec![fixture_leg("WAT", "RDG"), fixture_leg("RDG", "BRI")];
        let template_id = create_template(&pool, user_id, None, &legs)
            .await
            .expect("create template");

        let new_legs = vec![fixture_leg("EUS", "MAN")];
        let replaced = replace_template(
            &pool,
            template_id,
            user_id,
            Some("Renamed"),
            &new_legs,
            None,
            true,
            None,
            None,
            "manual",
            None,
            &TargetUpdate::default(),
        )
        .await
        .expect("replace template");
        assert!(replaced);

        let stored_legs = list_template_legs(&pool, template_id)
            .await
            .expect("list template legs");
        assert_eq!(stored_legs.len(), 1);
        assert_eq!(stored_legs[0].leg_order, 1);
        assert_eq!(stored_legs[0].origin_crs.as_deref(), Some("EUS"));
        assert_eq!(stored_legs[0].destination_crs.as_deref(), Some("MAN"));

        cleanup_user(&pool, user_id).await;
    }

    #[tokio::test]
    #[ignore = "requires a live database; see this plan's Global Constraints for the \
                DATABASE_URL incantation, then run with `cargo test -p api \
                replace_template_a_non_owner_cannot_replace_it_and_it_survives -- --ignored --test-threads=1`"]
    async fn replace_template_a_non_owner_cannot_replace_it_and_it_survives() {
        let pool = connect().await;
        let owner_id = "TEST-TEMPLATE-REPLACE-OWNER";
        let other_id = "TEST-TEMPLATE-REPLACE-OTHER";
        seed_user(&pool, owner_id).await;
        seed_user(&pool, other_id).await;

        let legs = vec![fixture_leg("WAT", "RDG")];
        let template_id = create_template(&pool, owner_id, Some("Original"), &legs)
            .await
            .expect("create template");

        let new_legs = vec![fixture_leg("EUS", "MAN")];
        let replaced = replace_template(
            &pool,
            template_id,
            other_id,
            Some("Hijacked"),
            &new_legs,
            None,
            true,
            None,
            None,
            "manual",
            None,
            &TargetUpdate::default(),
        )
        .await
        .expect("attempt replace as non-owner");
        assert!(!replaced);

        let template = get_owned_template(&pool, template_id, owner_id)
            .await
            .expect("read template")
            .expect("template still exists");
        assert_eq!(template.custom_name.as_deref(), Some("Original"));

        let stored_legs = list_template_legs(&pool, template_id)
            .await
            .expect("list template legs");
        assert_eq!(stored_legs.len(), 1);
        assert_eq!(stored_legs[0].origin_crs.as_deref(), Some("WAT"));

        cleanup_user(&pool, owner_id).await;
        cleanup_user(&pool, other_id).await;
    }

    /// DB2-15: `materialize_template` must do all its reads on its own
    /// transaction. With a one-connection pool, a read on the pool while
    /// the transaction holds the only connection can never be served and
    /// times out; before the fix this test failed with a pool timeout.
    #[tokio::test]
    #[ignore = "requires a live database; run with `DATABASE_URL=... cargo test -p api \
                materialize_template_needs_only_its_own_connection -- --ignored --test-threads=1`"]
    async fn materialize_template_needs_only_its_own_connection() {
        let pool = connect().await;
        let user_id = "TEST-TEMPLATE-ONE-CONN";
        cleanup_user(&pool, user_id).await;
        seed_user(&pool, user_id).await;
        let template_id = create_template(&pool, user_id, None, &[fixture_leg("WAT", "RDG")])
            .await
            .expect("create template");

        let database_url = std::env::var("DATABASE_URL").unwrap();
        let one_conn = PgPoolOptions::new()
            .max_connections(1)
            .acquire_timeout(std::time::Duration::from_secs(3))
            .connect(&database_url)
            .await
            .expect("connect one-connection pool");
        let materialized = materialize_template(
            &one_conn,
            template_id,
            user_id,
            "2026-09-22".parse().unwrap(),
        )
        .await
        .expect("materialize on a one-connection pool")
        .expect("template exists");
        assert_eq!(materialized.leg_ids.len(), 1);
        one_conn.close().await;
        cleanup_user(&pool, user_id).await;
    }

    #[tokio::test]
    #[ignore = "requires a live database; see this plan's Global Constraints for the \
                DATABASE_URL incantation, then run with `cargo test -p api \
                delete_template_the_owner_can_delete_it_and_produced_journeys_survive_orphaned -- --ignored --test-threads=1`"]
    async fn delete_template_the_owner_can_delete_it_and_produced_journeys_survive_orphaned() {
        let pool = connect().await;
        let user_id = "TEST-TEMPLATE-DELETE";
        seed_user(&pool, user_id).await;

        let legs = vec![fixture_leg("WAT", "RDG")];
        let template_id = create_template(&pool, user_id, None, &legs)
            .await
            .expect("create template");

        let materialized =
            materialize_template(&pool, template_id, user_id, "2026-09-22".parse().unwrap())
                .await
                .expect("materialize template")
                .expect("template exists to materialize");

        let deleted = delete_template(&pool, template_id, user_id)
            .await
            .expect("delete template");
        assert!(deleted);

        let gone = get_owned_template(&pool, template_id, user_id)
            .await
            .expect("query deleted template");
        assert!(gone.is_none());

        let source_template_id: Option<i64> =
            sqlx::query_scalar("SELECT source_template_id FROM journeys WHERE id = $1")
                .bind(materialized.journey_id)
                .fetch_one(&pool)
                .await
                .expect("read materialized journey's source_template_id");
        assert_eq!(source_template_id, None);

        // Materialized journey survives orphaned -- clean it up directly
        // since cleanup_user's own journey_templates delete already ran.
        sqlx::query("DELETE FROM journey_legs WHERE journey_id = $1")
            .bind(materialized.journey_id)
            .execute(&pool)
            .await
            .expect("cleanup materialized journey_legs");
        sqlx::query("DELETE FROM journeys WHERE id = $1")
            .bind(materialized.journey_id)
            .execute(&pool)
            .await
            .expect("cleanup materialized journey");

        cleanup_user(&pool, user_id).await;
    }

    #[tokio::test]
    #[ignore = "requires a live database; see this plan's Global Constraints for the \
                DATABASE_URL incantation, then run with `cargo test -p api \
                materialize_template_mints_a_journey_with_unmatched_legs_dated_the_target_date -- --ignored --test-threads=1`"]
    async fn materialize_template_mints_a_journey_with_unmatched_legs_dated_the_target_date() {
        let pool = connect().await;
        let user_id = "TEST-TEMPLATE-MATERIALIZE";
        seed_user(&pool, user_id).await;

        let legs = vec![fixture_leg("WAT", "RDG"), fixture_leg("RDG", "BRI")];
        let template_id = create_template(&pool, user_id, None, &legs)
            .await
            .expect("create template");

        // Load-bearing for this plan's Non-goals: even with
        // default_match_mode = 'auto', materialize_template must still
        // mint every leg 'unmatched' -- Phase B ignores this column
        // entirely.
        sqlx::query("UPDATE journey_templates SET default_match_mode = 'auto' WHERE id = $1")
            .bind(template_id)
            .execute(&pool)
            .await
            .expect("seed default_match_mode = auto");

        let target_date: NaiveDate = "2026-10-01".parse().unwrap();
        let materialized = materialize_template(&pool, template_id, user_id, target_date)
            .await
            .expect("materialize template")
            .expect("template exists to materialize");
        assert_eq!(materialized.leg_ids.len(), 2);

        #[derive(sqlx::FromRow)]
        struct LegRow {
            leg_order: i32,
            match_mode: String,
            train_subscription_id: Option<i64>,
            service_date: NaiveDate,
        }
        let mut rows: Vec<LegRow> = sqlx::query_as(
            "SELECT leg_order, match_mode, train_subscription_id, service_date \
             FROM journey_legs WHERE journey_id = $1 ORDER BY leg_order",
        )
        .bind(materialized.journey_id)
        .fetch_all(&pool)
        .await
        .expect("read materialized legs");
        rows.sort_by_key(|row| row.leg_order);

        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].leg_order, 1);
        assert_eq!(rows[1].leg_order, 2);
        for row in &rows {
            assert_eq!(row.match_mode, "unmatched");
            assert_eq!(row.train_subscription_id, None);
            assert_eq!(row.service_date, target_date);
        }

        sqlx::query("DELETE FROM journey_legs WHERE journey_id = $1")
            .bind(materialized.journey_id)
            .execute(&pool)
            .await
            .expect("cleanup materialized journey_legs");
        sqlx::query("DELETE FROM journeys WHERE id = $1")
            .bind(materialized.journey_id)
            .execute(&pool)
            .await
            .expect("cleanup materialized journey");
        cleanup_user(&pool, user_id).await;
    }

    #[tokio::test]
    #[ignore = "requires a live database; see this plan's Global Constraints for the \
                DATABASE_URL incantation, then run with `cargo test -p api \
                materialize_template_with_no_window_bounds_produces_a_fully_open_leg \
                -- --ignored --test-threads=1`"]
    async fn materialize_template_with_no_window_bounds_produces_a_fully_open_leg() {
        // Regression test for this plan's Judgment Call 2
        // (`validate_template_leg`'s own doc comment, and this module's
        // sibling `no_window_bound_is_required_unlike_validate_window_leg`
        // test): a template leg is allowed to carry NO time window at
        // all, and `materialize_template` must copy that verbatim onto
        // the minted `journey_legs` row -- all four of
        // `depart_after`/`depart_before`/`arrive_after`/`arrive_before`
        // stay `NULL`, not defaulted to anything.
        //
        // ALSO covers the 19-pass security/bug review's journeys-area
        // Medium finding 1: despite all four bounds being `NULL`,
        // `window_searched` must still come back `true` -- otherwise this
        // is byte-for-byte the same row shape as a `pin`/`knownTrain`-mode
        // leg, and `JourneyLegCard.tsx`'s `hasWindow` gate would
        // permanently hide "Change train" once this leg is matched.
        let pool = connect().await;
        let user_id = "TEST-TEMPLATE-MATERIALIZE-OPEN-WINDOW";
        seed_user(&pool, user_id).await;

        let legs = vec![TemplateLegInput {
            origin_crs: Some("WAT".to_string()),
            destination_crs: Some("RDG".to_string()),
            depart_after: None,
            depart_before: None,
            arrive_after: None,
            arrive_before: None,
        }];
        let template_id = create_template(&pool, user_id, None, &legs)
            .await
            .expect("create template");

        let target_date: NaiveDate = "2026-10-01".parse().unwrap();
        let materialized = materialize_template(&pool, template_id, user_id, target_date)
            .await
            .expect("materialize template")
            .expect("template exists to materialize");
        assert_eq!(materialized.leg_ids.len(), 1);

        #[derive(sqlx::FromRow)]
        struct LegWindowRow {
            depart_after: Option<NaiveTime>,
            depart_before: Option<NaiveTime>,
            arrive_after: Option<NaiveTime>,
            arrive_before: Option<NaiveTime>,
            match_mode: String,
            window_searched: bool,
        }
        let row: LegWindowRow = sqlx::query_as(
            "SELECT depart_after, depart_before, arrive_after, arrive_before, match_mode, \
                    window_searched \
             FROM journey_legs WHERE id = $1",
        )
        .bind(materialized.leg_ids[0])
        .fetch_one(&pool)
        .await
        .expect("read materialized leg");
        assert_eq!(row.depart_after, None);
        assert_eq!(row.depart_before, None);
        assert_eq!(row.arrive_after, None);
        assert_eq!(row.arrive_before, None);
        assert_eq!(row.match_mode, "unmatched");
        assert!(
            row.window_searched,
            "a template leg is always a search, even with a fully-open window -- \
             window_searched must be true so \"Change train\" survives the first match"
        );

        sqlx::query("DELETE FROM journey_legs WHERE journey_id = $1")
            .bind(materialized.journey_id)
            .execute(&pool)
            .await
            .expect("cleanup materialized journey_legs");
        sqlx::query("DELETE FROM journeys WHERE id = $1")
            .bind(materialized.journey_id)
            .execute(&pool)
            .await
            .expect("cleanup materialized journey");
        cleanup_user(&pool, user_id).await;
    }

    #[tokio::test]
    #[ignore = "requires a live database; see this plan's Global Constraints for the \
                DATABASE_URL incantation, then run with `cargo test -p api \
                materialize_template_a_non_owner_gets_none -- --ignored --test-threads=1`"]
    async fn materialize_template_a_non_owner_gets_none() {
        let pool = connect().await;
        let owner_id = "TEST-TEMPLATE-MAT-OWNER";
        let other_id = "TEST-TEMPLATE-MAT-OTHER";
        seed_user(&pool, owner_id).await;
        seed_user(&pool, other_id).await;

        let legs = vec![fixture_leg("WAT", "RDG")];
        let template_id = create_template(&pool, owner_id, None, &legs)
            .await
            .expect("create template");

        let result =
            materialize_template(&pool, template_id, other_id, "2026-09-22".parse().unwrap())
                .await
                .expect("attempt materialize as non-owner");
        assert!(result.is_none());

        cleanup_user(&pool, owner_id).await;
        cleanup_user(&pool, other_id).await;
    }

    /// "Run now" while the account is being deleted waits for the deletion
    /// holding nothing it needs, then finds no regular journey.
    #[tokio::test]
    #[ignore = "requires a live database: DATABASE_URL"]
    async fn materialize_template_during_account_deletion_holds_nothing_it_needs() {
        let pool = connect().await;
        let user_id = "TEST-TEMPLATE-MAT-ACCOUNT";
        seed_user(&pool, user_id).await;
        let template_id = create_template(&pool, user_id, None, &[fixture_leg("WAT", "RDG")])
            .await
            .expect("create template");

        // As `data::account::delete_account` does, step by step.
        let mut tx = pool.begin().await.unwrap();
        sqlx::query("SELECT id FROM users WHERE id = $1 FOR UPDATE")
            .bind(user_id)
            .execute(&mut *tx)
            .await
            .unwrap();
        let (materialized, ()) = tokio::join!(
            materialize_template(&pool, template_id, user_id, "2026-09-22".parse().unwrap()),
            async {
                crate::test_support::wait_for_lock_waiters(&pool, 1).await;
                sqlx::query("SELECT id FROM journey_templates WHERE id = $1 FOR UPDATE NOWAIT")
                    .bind(template_id)
                    .execute(&mut *tx)
                    .await
                    .expect("the waiting \"Run now\" doesn't hold the regular journey");
                sqlx::query("DELETE FROM users WHERE id = $1")
                    .bind(user_id)
                    .execute(&mut *tx)
                    .await
                    .unwrap();
                tx.commit().await.unwrap();
            }
        );
        assert!(materialized.expect("not an error").is_none());
    }

    #[tokio::test]
    #[ignore = "requires a live database; see this plan's Global Constraints for the \
                DATABASE_URL incantation, then run with `cargo test -p api \
                materialize_template_racing_a_concurrent_delete_never_errors -- --ignored --test-threads=1`"]
    // 2026-09 Signal Box Audit Low finding regression test: before this
    // fix, `get_owned_template`/`list_template_legs` read OUTSIDE
    // `materialize_template`'s own transaction, leaving a window where a
    // concurrent `delete_template` could remove the row in between --
    // turning the later `INSERT INTO journeys (..., source_template_id)`
    // into a foreign-key-violation database error, surfaced by the route
    // as a confusing 500 rather than the clean 404 "no such template"
    // already produces. The in-transaction `FOR UPDATE` recheck added by
    // that fix must make `materialize_template` come back `Ok(...)` no
    // matter which of these two concurrent operations wins -- never `Err`.
    async fn materialize_template_racing_a_concurrent_delete_never_errors() {
        let pool = connect().await;
        let user_id = "TEST-TEMPLATE-MAT-RACE";
        seed_user(&pool, user_id).await;

        let legs = vec![fixture_leg("WAT", "RDG")];
        let template_id = create_template(&pool, user_id, None, &legs)
            .await
            .expect("create template");

        let pool_a = pool.clone();
        let pool_b = pool.clone();
        let (materialize_result, _delete_result) = tokio::join!(
            materialize_template(&pool_a, template_id, user_id, "2026-09-22".parse().unwrap()),
            delete_template(&pool_b, template_id, user_id),
        );

        let materialized =
            materialize_result.expect("materialize must never error under this race");

        if let Some(materialized) = materialized {
            sqlx::query("DELETE FROM journey_legs WHERE id = ANY($1)")
                .bind(&materialized.leg_ids)
                .execute(&pool)
                .await
                .expect("cleanup materialized journey_legs");
            sqlx::query("DELETE FROM journeys WHERE id = $1")
                .bind(materialized.journey_id)
                .execute(&pool)
                .await
                .expect("cleanup materialized journey");
        }
        // Whichever operation actually won the race, make sure the
        // template itself is gone before cleanup -- a no-op if
        // `delete_template` already won.
        sqlx::query("DELETE FROM journey_templates WHERE id = $1")
            .bind(template_id)
            .execute(&pool)
            .await
            .expect("cleanup template if delete lost the race");

        cleanup_user(&pool, user_id).await;
    }

    #[tokio::test]
    #[ignore = "requires a live database; see this plan's Global Constraints for the \
                DATABASE_URL incantation, then run with `cargo test -p api \
                materialize_template_racing_a_concurrent_replace_never_mixes_old_and_new_state \
                -- --ignored --test-threads=1`"]
    // M12 regression (2026-09 security/bug review, Repeater Signal):
    // before this fix, `get_owned_template`/`list_template_legs` read
    // OUTSIDE the transaction that later takes the `FOR UPDATE` lock --
    // the lock was real, but acquired too late to protect those reads,
    // only the `INSERT`s after it. A `replace_template` landing in that
    // window (which both renames the template and wholesale-replaces its
    // legs, all under ITS OWN lock on the same row) could still race in
    // between the read and the lock, so the minted journey could combine
    // the OLD custom_name with the NEW legs (or vice versa) -- a state
    // that never existed in `journey_templates`/`journey_template_legs`
    // at any single instant. With the lock acquired first, every
    // `materialize_template` outcome must be entirely pre-replace or
    // entirely post-replace, never a mix.
    async fn materialize_template_racing_a_concurrent_replace_never_mixes_old_and_new_state() {
        let pool = connect().await;
        let user_id = "TEST-TEMPLATE-MAT-REPLACE-RACE";
        seed_user(&pool, user_id).await;

        let old_legs = vec![fixture_leg("WAT", "RDG")];
        let template_id = create_template(&pool, user_id, Some("Old Name"), &old_legs)
            .await
            .expect("create template");

        let new_legs = vec![fixture_leg("EUS", "MAN")];
        let pool_a = pool.clone();
        let pool_b = pool.clone();
        let no_target = TargetUpdate::default();
        let (materialize_result, replace_result) = tokio::join!(
            materialize_template(&pool_a, template_id, user_id, "2026-09-22".parse().unwrap()),
            replace_template(
                &pool_b,
                template_id,
                user_id,
                Some("New Name"),
                &new_legs,
                None,
                true,
                None,
                None,
                "manual",
                None,
                &no_target,
            ),
        );

        assert!(replace_result.expect("replace must never error under this race"));
        let materialized =
            materialize_result.expect("materialize must never error under this race");

        if let Some(materialized) = materialized {
            let (custom_name,): (Option<String>,) =
                sqlx::query_as("SELECT custom_name FROM journeys WHERE id = $1")
                    .bind(materialized.journey_id)
                    .fetch_one(&pool)
                    .await
                    .expect("read back the minted journey's custom_name");
            let leg_origins: Vec<Option<String>> = sqlx::query_scalar(
                "SELECT origin_crs FROM journey_legs WHERE id = ANY($1) ORDER BY leg_order",
            )
            .bind(&materialized.leg_ids)
            .fetch_all(&pool)
            .await
            .expect("read back the minted legs' origin_crs");

            let is_entirely_pre_replace = custom_name.as_deref() == Some("Old Name")
                && leg_origins == vec![Some("WAT".to_string())];
            let is_entirely_post_replace = custom_name.as_deref() == Some("New Name")
                && leg_origins == vec![Some("EUS".to_string())];
            assert!(
                is_entirely_pre_replace || is_entirely_post_replace,
                "a minted journey must reflect either the pre-replace or the post-replace \
                 template state, never a mix of both (custom_name={custom_name:?}, \
                 leg_origins={leg_origins:?})"
            );

            sqlx::query("DELETE FROM journey_legs WHERE id = ANY($1)")
                .bind(&materialized.leg_ids)
                .execute(&pool)
                .await
                .expect("cleanup materialized journey_legs");
            sqlx::query("DELETE FROM journeys WHERE id = $1")
                .bind(materialized.journey_id)
                .execute(&pool)
                .await
                .expect("cleanup materialized journey");
        }

        sqlx::query("DELETE FROM journey_template_legs WHERE template_id = $1")
            .bind(template_id)
            .execute(&pool)
            .await
            .expect("cleanup template legs");
        sqlx::query("DELETE FROM journey_templates WHERE id = $1")
            .bind(template_id)
            .execute(&pool)
            .await
            .expect("cleanup template");

        cleanup_user(&pool, user_id).await;
    }

    #[tokio::test]
    #[ignore = "requires a live database; see this plan's Global Constraints for the \
                DATABASE_URL incantation, then run with `cargo test -p api \
                materialize_template_can_be_called_twice_for_the_same_date_and_mints_two_journeys -- --ignored --test-threads=1`"]
    async fn materialize_template_can_be_called_twice_for_the_same_date_and_mints_two_journeys() {
        let pool = connect().await;
        let user_id = "TEST-TEMPLATE-MAT-TWICE";
        seed_user(&pool, user_id).await;

        let legs = vec![fixture_leg("WAT", "RDG")];
        let template_id = create_template(&pool, user_id, None, &legs)
            .await
            .expect("create template");

        let service_date: NaiveDate = "2026-09-22".parse().unwrap();
        let first = materialize_template(&pool, template_id, user_id, service_date)
            .await
            .expect("materialize first time")
            .expect("template exists");
        let second = materialize_template(&pool, template_id, user_id, service_date)
            .await
            .expect("materialize second time")
            .expect("template exists");

        assert_ne!(first.journey_id, second.journey_id);

        for journey_id in [first.journey_id, second.journey_id] {
            let source_template_id: Option<i64> =
                sqlx::query_scalar("SELECT source_template_id FROM journeys WHERE id = $1")
                    .bind(journey_id)
                    .fetch_one(&pool)
                    .await
                    .expect("read source_template_id");
            assert_eq!(source_template_id, Some(template_id));

            sqlx::query("DELETE FROM journey_legs WHERE journey_id = $1")
                .bind(journey_id)
                .execute(&pool)
                .await
                .expect("cleanup materialized journey_legs");
            sqlx::query("DELETE FROM journeys WHERE id = $1")
                .bind(journey_id)
                .execute(&pool)
                .await
                .expect("cleanup materialized journey");
        }

        cleanup_user(&pool, user_id).await;
    }

    #[tokio::test]
    #[ignore = "requires a live database; see this plan's Global Constraints for the \
                DATABASE_URL incantation, then run with `cargo test -p api \
                materialize_template_copies_a_nullable_window_verbatim -- --ignored --test-threads=1`"]
    async fn materialize_template_copies_a_nullable_window_verbatim() {
        let pool = connect().await;
        let user_id = "TEST-TEMPLATE-MAT-NULL-WINDOW";
        seed_user(&pool, user_id).await;

        let legs = vec![TemplateLegInput {
            origin_crs: Some("WAT".to_string()),
            destination_crs: Some("RDG".to_string()),
            depart_after: None,
            depart_before: None,
            arrive_after: None,
            arrive_before: None,
        }];
        let template_id = create_template(&pool, user_id, None, &legs)
            .await
            .expect("create template");

        let materialized =
            materialize_template(&pool, template_id, user_id, "2026-09-22".parse().unwrap())
                .await
                .expect("materialize template")
                .expect("template exists");

        #[derive(sqlx::FromRow)]
        struct LegRow {
            origin_crs: Option<String>,
            destination_crs: Option<String>,
            depart_after: Option<NaiveTime>,
            depart_before: Option<NaiveTime>,
            arrive_after: Option<NaiveTime>,
            arrive_before: Option<NaiveTime>,
        }
        let row: LegRow = sqlx::query_as(
            "SELECT origin_crs, destination_crs, depart_after, depart_before, \
                    arrive_after, arrive_before \
             FROM journey_legs WHERE journey_id = $1",
        )
        .bind(materialized.journey_id)
        .fetch_one(&pool)
        .await
        .expect("read materialized leg");

        assert_eq!(row.origin_crs.as_deref(), Some("WAT"));
        assert_eq!(row.destination_crs.as_deref(), Some("RDG"));
        assert_eq!(row.depart_after, None);
        assert_eq!(row.depart_before, None);
        assert_eq!(row.arrive_after, None);
        assert_eq!(row.arrive_before, None);

        sqlx::query("DELETE FROM journey_legs WHERE journey_id = $1")
            .bind(materialized.journey_id)
            .execute(&pool)
            .await
            .expect("cleanup materialized journey_legs");
        sqlx::query("DELETE FROM journeys WHERE id = $1")
            .bind(materialized.journey_id)
            .execute(&pool)
            .await
            .expect("cleanup materialized journey");
        cleanup_user(&pool, user_id).await;
    }
}
