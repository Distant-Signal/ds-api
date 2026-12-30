//! The regular journeys plan sweep against a live database
//! (`DATABASE_URL`), on synthetic days. Four trains ZPA (RGTSTA) to ZPB
//! (RGTSTB): RG0001 SW 07:50-08:30, RG0002 SW 08:12-08:45 (the usual),
//! RG0003 GW 08:10-08:40 and RG0004 SW 08:40-09:10. The sweep runs the
//! evening before (19:00 London) unless a test says otherwise.

use axum::body::Body;
use axum::http::{Request, StatusCode, header};
use chrono::{DateTime, NaiveDate, Utc};
use serde_json::Value;
use sqlx::PgPool;
use tower::ServiceExt;

use super::*;
use crate::auth::hash_session_token;
use crate::data::regular_journeys::{PlanRecurrence, PlanTemplateInput, TemplateTarget};
use crate::test_support::{FixtureCleanup, assert_synthetic_date, wait_for_lock_waiters};

const USER: &str = "TEST-REGULAR-PLAN-USER";
/// The day most tests plan.
const DATE: &str = "2099-07-07";
/// The STP cancellation test's own day (it changes the timetable).
const STP_DATE: &str = "2099-07-14";
/// The day before it.
const EVE_OF_STP: &str = "2099-07-13";
/// A day with no timetable.
const UNPUBLISHED_DATE: &str = "2099-07-08";

fn day(text: &str) -> NaiveDate {
    let date: NaiveDate = text.parse().expect("date");
    assert_synthetic_date(date);
    date
}

/// `h:m` London time on `date` (BST in July).
fn london(date: NaiveDate, h: u32, m: u32) -> DateTime<Utc> {
    common::zone::london_to_utc_earliest(date.and_hms_opt(h, m, 0).unwrap()).unwrap()
}

/// 19:00 London the evening before `date`.
fn evening_before(date: NaiveDate) -> DateTime<Utc> {
    london(date.pred_opt().unwrap(), 19, 0)
}

async fn exec(pool: &PgPool, sql: &str) {
    sqlx::query(sql).execute(pool).await.expect(sql);
}

async fn cleanup(pool: &PgPool) -> FixtureCleanup {
    let mut statements = vec![
        format!("DELETE FROM journeys WHERE user_id = '{USER}'"),
        format!("DELETE FROM journey_templates WHERE user_id = '{USER}'"),
        format!("DELETE FROM train_subscriptions WHERE user_id = '{USER}'"),
        format!("DELETE FROM sessions WHERE user_id = '{USER}'"),
        format!("DELETE FROM users WHERE id = '{USER}'"),
        "DELETE FROM tiploc_crs WHERE tiploc IN ('RGTSTA', 'RGTSTB', 'RGTSTX')".to_string(),
    ];
    for date in [DATE, EVE_OF_STP, STP_DATE, UNPUBLISHED_DATE] {
        statements.extend([
            format!("DELETE FROM tracked_stop_boards WHERE service_date = '{date}'"),
            format!("DELETE FROM trains WHERE service_date = '{date}'"),
            format!("DELETE FROM schedule_calling_points_full WHERE service_date = '{date}'"),
            format!("DELETE FROM schedule_destination_departures WHERE service_date = '{date}'"),
            format!("DELETE FROM schedule_services WHERE service_date = '{date}'"),
        ]);
    }
    FixtureCleanup::new(pool, statements).await
}

const TRAINS: [(&str, &str, &str, &str); 4] = [
    ("RG0001", "07:50", "08:30", "SW"),
    ("RG0002", "08:12", "08:45", "SW"),
    ("RG0003", "08:10", "08:40", "GW"),
    ("RG0004", "08:40", "09:10", "SW"),
];

async fn seed_timetable(pool: &PgPool, date: &str) {
    exec(
        pool,
        "INSERT INTO tiploc_crs (tiploc, crs, station_name, stanox, source_sequence) VALUES \
         ('RGTSTA', 'ZPA', 'Regular A', 'RGA', 1), ('RGTSTB', 'ZPB', 'Regular B', 'RGB', 1) \
         ON CONFLICT DO NOTHING",
    )
    .await;
    for (uid, dep, arr, operator) in TRAINS {
        exec(
            pool,
            &format!(
                "INSERT INTO schedule_calling_points_full \
                     (service_date, uid, seq, tiploc, kind, booked_departure, public_departure, \
                      booked_arrival, public_arrival, day_offset, can_board, can_alight) VALUES \
                 ('{date}', '{uid}', 1, 'RGTSTA', 'origin', '{dep}', '{dep}', NULL, NULL, 0, TRUE, TRUE), \
                 ('{date}', '{uid}', 2, 'RGTSTB', 'terminate', NULL, NULL, '{arr}', '{arr}', 0, TRUE, TRUE)"
            ),
        )
        .await;
        exec(
            pool,
            &format!(
                "INSERT INTO schedule_destination_departures \
                     (service_date, destination_crs, scheduled, train_uid, origin_crs, \
                      destination_arrival, operator_atoc, public_departure, \
                      public_destination_arrival) \
                 VALUES ('{date}', 'ZPB', '{dep}', '{uid}', 'ZPA', '{arr}', '{operator}', \
                         '{dep}', '{arr}')"
            ),
        )
        .await;
        exec(
            pool,
            &format!(
                "INSERT INTO schedule_services (service_date, uid, mode, stp, operator_atoc) \
                 VALUES ('{date}', '{uid}', 'train', 'P', '{operator}')"
            ),
        )
        .await;
    }
}

async fn seed_user(pool: &PgPool) -> String {
    exec(
        pool,
        &format!("INSERT INTO users (id, name) VALUES ('{USER}', '{USER}') ON CONFLICT DO NOTHING"),
    )
    .await;
    let raw = format!("test-raw-session-token-for-{USER}");
    sqlx::query(
        "INSERT INTO sessions (id, user_id, refresh_token, created_at, expires_at) \
         VALUES ($1, $2, NULL, NOW(), NOW() + make_interval(days => 14)) \
         ON CONFLICT (id) DO UPDATE SET user_id = EXCLUDED.user_id, \
             expires_at = EXCLUDED.expires_at",
    )
    .bind(hash_session_token(&raw))
    .bind(USER)
    .execute(pool)
    .await
    .expect("seed session");
    raw
}

/// A regular journey ZPA to ZPB in `mode` with target `kind` at `time`,
/// whose usual train is `usual_uid` leaving at `usual_departs` run by
/// `usual_operator`, and its occurrence on `date` (unmatched, as the
/// notifier mints it). Returns the occurrence's journey id.
async fn occurrence(
    pool: &PgPool,
    mode: &str,
    kind: &str,
    time: &str,
    usual: (&str, &str, &str),
    date: NaiveDate,
) -> i64 {
    let (usual_uid, usual_departs, usual_operator) = usual;
    let legs = serde_json::json!([{
        "kind": "train", "trainUid": usual_uid, "atocCode": usual_operator,
        "originCrs": "ZPA", "destinationCrs": "ZPB", "departs": usual_departs
    }]);
    occurrence_of(pool, mode, kind, time, legs, date).await
}

/// [`occurrence`] whose usual itinerary has `legs`.
async fn occurrence_of(
    pool: &PgPool,
    mode: &str,
    kind: &str,
    time: &str,
    legs: Value,
    date: NaiveDate,
) -> i64 {
    let usual_itinerary =
        serde_json::from_value(serde_json::json!({ "legs": legs })).expect("usual itinerary");
    let outcome = regular_journeys::create_plan_templates(
        pool,
        USER,
        &PlanRecurrence {
            days_of_week: Some(127),
            starts_on: None,
            ends_on: None,
            default_match_mode: mode.to_string(),
            skip_bank_holidays: true,
            pattern: None,
        },
        &PlanTemplateInput {
            custom_name: None,
            origin_crs: "ZPA".to_string(),
            destination_crs: "ZPB".to_string(),
            target: TemplateTarget {
                kind: kind.to_string(),
                time: time.parse().expect("time"),
                day_offset: 0,
            },
            plan_options: None,
            usual_itinerary,
            station_buffer_minutes: None,
            day_overrides: Vec::new(),
        },
        None,
    )
    .await
    .expect("create template");
    let regular_journeys::CreatePlanOutcome::Created { id, .. } = outcome else {
        panic!("over the cap");
    };
    journey_templates::materialize_template(pool, id, USER, date)
        .await
        .expect("mint")
        .expect("template exists")
        .journey_id
}

fn config() -> SweepConfig {
    SweepConfig {
        enabled: true,
        ..SweepConfig::default()
    }
}

/// `(status, plan)` of an occurrence.
async fn plan_of(pool: &PgPool, journey_id: i64) -> (Option<String>, Value) {
    let (status, plan): (Option<String>, Option<Value>) =
        sqlx::query_as("SELECT regular_plan_status, regular_plan FROM journeys WHERE id = $1")
            .bind(journey_id)
            .fetch_one(pool)
            .await
            .expect("read plan");
    (status, plan.unwrap_or(Value::Null))
}

/// Each leg's `(train UID, match_mode)`, in order.
async fn legs_of(pool: &PgPool, journey_id: i64) -> Vec<(Option<String>, String)> {
    sqlx::query_as(
        "SELECT tr.train_uid, jl.match_mode FROM journey_legs jl \
         LEFT JOIN train_subscriptions ts ON ts.id = jl.train_subscription_id \
         LEFT JOIN trains tr ON tr.id = ts.trains_id \
         WHERE jl.journey_id = $1 ORDER BY jl.leg_order",
    )
    .bind(journey_id)
    .fetch_all(pool)
    .await
    .expect("read legs")
}

fn chosen_uid(plan: &Value) -> &str {
    plan["choice"]["legs"][0]["trainUid"]
        .as_str()
        .unwrap_or_default()
}

fn app(pool: &PgPool) -> App {
    crate::test_support::inert_app(pool.clone())
}

#[tokio::test]
#[ignore = "requires a live database: DATABASE_URL"]
async fn remind_mode_suggests_the_usual_train_and_commits_nothing() {
    let pool = connect().await;
    let _cleanup = cleanup(&pool).await;
    seed_timetable(&pool, DATE).await;
    seed_user(&pool).await;
    let date = day(DATE);
    let journey = occurrence(
        &pool,
        "manual",
        "depart_after",
        "07:45",
        ("RG0002", "08:12", "SW"),
        date,
    )
    .await;

    let swept = run_sweep(&app(&pool), &config(), evening_before(date))
        .await
        .expect("sweep");
    assert_eq!((swept.occurrences, swept.suggested), (1, 1), "{swept:?}");
    let (status, plan) = plan_of(&pool, journey).await;
    assert_eq!(status.as_deref(), Some("suggested"));
    assert_eq!(plan["reason"], "usual", "{plan}");
    assert_eq!(chosen_uid(&plan), "RG0002", "{plan}");
    // The other trains, by departure.
    let alternatives: Vec<&str> = plan["alternatives"]
        .as_array()
        .expect("alternatives")
        .iter()
        .map(|option| option["legs"][0]["trainUid"].as_str().unwrap())
        .collect();
    assert_eq!(alternatives, ["RG0001", "RG0003", "RG0004"]);
    // Nothing committed: the leg is still unmatched.
    assert_eq!(
        legs_of(&pool, journey).await,
        [(None, "unmatched".to_string())]
    );

    // Planned against this publish: not due again the same evening.
    let swept = run_sweep(
        &app(&pool),
        &config(),
        evening_before(date) + Duration::minutes(5),
    )
    .await
    .expect("sweep");
    assert_eq!(swept.occurrences, 0, "{swept:?}");
}

#[tokio::test]
#[ignore = "requires a live database: DATABASE_URL"]
async fn a_new_uid_falls_back_to_the_same_operator_and_arrive_by_takes_the_latest() {
    let pool = connect().await;
    let _cleanup = cleanup(&pool).await;
    seed_timetable(&pool, DATE).await;
    seed_user(&pool).await;
    let date = day(DATE);
    // The usual SW train had another UID and left at 08:14.
    let renamed = occurrence(
        &pool,
        "manual",
        "depart_after",
        "07:45",
        ("RG9999", "08:14", "SW"),
        date,
    )
    .await;
    // Arrive by 08:46, with no usual train that day: the latest departure
    // that makes it, RG0002 (08:12), not RG0003 (08:10).
    let arrive_by = occurrence(
        &pool,
        "manual",
        "arrive_by",
        "08:46",
        ("RG8888", "06:00", "XR"),
        date,
    )
    .await;

    let swept = run_sweep(&app(&pool), &config(), evening_before(date))
        .await
        .expect("sweep");
    assert_eq!(swept.suggested, 2, "{swept:?}");
    let (_, plan) = plan_of(&pool, renamed).await;
    assert_eq!(plan["reason"], "same_operator", "{plan}");
    assert_eq!(chosen_uid(&plan), "RG0002", "{plan}");
    let (_, plan) = plan_of(&pool, arrive_by).await;
    assert_eq!(plan["reason"], "best", "{plan}");
    assert_eq!(chosen_uid(&plan), "RG0002", "{plan}");
    // The next latest departures, each arriving a minute before the last
    // (DS-398: arriving by RG0002's own 08:45 found it twice).
    let alternatives: Vec<&str> = plan["alternatives"]
        .as_array()
        .expect("alternatives")
        .iter()
        .filter_map(|option| option["legs"][0]["trainUid"].as_str())
        .collect();
    // Taken latest departure first, listed by departure.
    assert_eq!(alternatives, ["RG0001", "RG0003"], "{plan}");
}

#[tokio::test]
#[ignore = "requires a live database: DATABASE_URL"]
async fn nothing_is_decided_on_an_unpublished_day() {
    let pool = connect().await;
    let _cleanup = cleanup(&pool).await;
    seed_user(&pool).await;
    let date = day(UNPUBLISHED_DATE);
    let journey = occurrence(
        &pool,
        "auto",
        "depart_after",
        "07:45",
        ("RG0002", "08:12", "SW"),
        date,
    )
    .await;

    let swept = run_sweep(&app(&pool), &config(), evening_before(date))
        .await
        .expect("sweep");
    assert_eq!((swept.pending, swept.no_service), (1, 0), "{swept:?}");
    let (status, plan) = plan_of(&pool, journey).await;
    assert_eq!(status.as_deref(), Some("pending"));
    assert!(plan.is_null(), "{plan}");
    assert_eq!(
        legs_of(&pool, journey).await,
        [(None, "unmatched".to_string())]
    );
}

/// RG0002 is taken out of `STP_DATE`'s timetable by a new publish.
async fn cancel_the_usual_train(owner: &PgPool) {
    withdraw(owner, "RG0002").await;
}

/// Takes the train `uid` out of [`STP_DATE`]'s timetable, with a new publish.
async fn withdraw(owner: &PgPool, uid: &str) {
    for (table, column) in [
        ("schedule_calling_points_full", "uid"),
        ("schedule_destination_departures", "train_uid"),
    ] {
        exec(
            owner,
            &format!(
                "DELETE FROM {table} WHERE service_date = '{STP_DATE}' AND {column} = '{uid}'"
            ),
        )
        .await;
    }
    publish(owner, uid).await;
}

/// A new schedule publish, named after `what` changed.
async fn publish(owner: &PgPool, what: &str) {
    exec(
        owner,
        &format!(
            "INSERT INTO schedule_reference_publishes (delivery, completed_at) \
             SELECT 'TEST-REGULAR-PLAN-{what}', \
                    COALESCE(max(completed_at), now()) + interval '1 second' \
             FROM schedule_reference_publishes"
        ),
    )
    .await;
}

/// The owner's pool, for [`withdraw`], and the cleanup of its publishes.
async fn publisher(pool: &PgPool) -> (PgPool, FixtureCleanup) {
    let owner = ds_store::test_support::schedule_fixture_pool(pool).await;
    let publishes = "DELETE FROM schedule_reference_publishes \
                     WHERE delivery LIKE 'TEST-REGULAR-PLAN-%'";
    let cleanup = FixtureCleanup::new(&owner, [publishes.to_string()]).await;
    (owner, cleanup)
}

#[tokio::test]
#[ignore = "requires a live database: DATABASE_URL"]
async fn auto_mode_commits_and_the_morning_check_replans_an_stp_cancellation() {
    let pool = connect().await;
    let _cleanup = cleanup(&pool).await;
    seed_timetable(&pool, STP_DATE).await;
    seed_user(&pool).await;
    let owner = ds_store::test_support::schedule_fixture_pool(&pool).await;
    let _publishes = FixtureCleanup::new(
        &owner,
        [
            "DELETE FROM schedule_reference_publishes WHERE delivery LIKE 'TEST-REGULAR-PLAN-%'"
                .to_string(),
        ],
    )
    .await;
    let date = day(STP_DATE);
    let journey = occurrence(
        &pool,
        "auto",
        "depart_after",
        "07:45",
        ("RG0002", "08:12", "SW"),
        date,
    )
    .await;

    let swept = run_sweep(&app(&pool), &config(), evening_before(date))
        .await
        .expect("sweep");
    assert_eq!(swept.committed, 1, "{swept:?}");
    let legs = legs_of(&pool, journey).await;
    assert_eq!(legs, [(Some("RG0002".to_string()), "auto".to_string())]);
    let (status, plan) = plan_of(&pool, journey).await;
    assert_eq!(status.as_deref(), Some("committed"));
    let leg_id: i64 = sqlx::query_scalar("SELECT id FROM journey_legs WHERE journey_id = $1")
        .bind(journey)
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(plan["sweepLegIds"], serde_json::json!([leg_id]), "{plan}");
    // Revision 1, the booked plan, was refreshed with the train.
    let (revisions, booked): (i64, Option<DateTime<Utc>>) = sqlx::query_as(
        "SELECT (SELECT count(*) FROM journey_revisions WHERE journey_id = $1), \
                (SELECT rl.booked_departure FROM journey_revisions r \
                 JOIN journey_revision_legs rl ON rl.revision_id = r.id \
                 WHERE r.journey_id = $1 AND r.revision_no = 1)",
    )
    .bind(journey)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!((revisions, booked), (1, Some(london(date, 8, 12))));

    // The morning check with nothing changed keeps the legs.
    let swept = run_sweep(&app(&pool), &config(), london(date, 5, 10))
        .await
        .expect("sweep");
    assert_eq!((swept.occurrences, swept.kept), (1, 1), "{swept:?}");

    // An STP cancellation of RG0002 arrives with a new publish; the next
    // morning check (here, the first after the publish) replans: no SW
    // train within 5 minutes, so the earliest arrival, RG0001.
    cancel_the_usual_train(&owner).await;
    let swept = run_sweep(&app(&pool), &config(), london(date, 5, 20))
        .await
        .expect("sweep");
    assert_eq!(swept.committed, 1, "{swept:?}");
    assert_eq!(
        legs_of(&pool, journey).await,
        [(Some("RG0001".to_string()), "auto".to_string())]
    );
    let (_, plan) = plan_of(&pool, journey).await;
    assert_eq!(plan["reason"], "best", "{plan}");
}

#[tokio::test]
#[ignore = "requires a live database: DATABASE_URL"]
async fn a_journey_with_a_break_or_a_started_one_is_left_alone() {
    let pool = connect().await;
    let _cleanup = cleanup(&pool).await;
    seed_timetable(&pool, DATE).await;
    seed_user(&pool).await;
    let date = day(DATE);
    let broken = occurrence(
        &pool,
        "auto",
        "depart_after",
        "07:45",
        ("RG0002", "08:12", "SW"),
        date,
    )
    .await;
    sqlx::query(
        "INSERT INTO journey_breaks (journey_id, user_id, cause, fault, severity, \
             break_position, fingerprint, status) \
         VALUES ($1, $2, 'cancelled', 'operator', 3, 1, 'f', 'dismissed')",
    )
    .bind(broken)
    .bind(USER)
    .execute(&pool)
    .await
    .expect("seed break");

    let swept = run_sweep(&app(&pool), &config(), evening_before(date))
        .await
        .expect("sweep");
    assert_eq!(swept.occurrences, 0, "{swept:?}");
    assert_eq!(plan_of(&pool, broken).await.0, None);
    assert_eq!(
        legs_of(&pool, broken).await,
        [(None, "unmatched".to_string())]
    );

    // Once its booked first departure has passed, a journey has started.
    exec(
        &pool,
        &format!("DELETE FROM journey_breaks WHERE journey_id = {broken}"),
    )
    .await;
    exec(
        &pool,
        &format!(
            "UPDATE journey_revision_legs SET booked_departure = '{}' \
             WHERE revision_id IN (SELECT id FROM journey_revisions WHERE journey_id = {broken})",
            london(date, 7, 0).to_rfc3339()
        ),
    )
    .await;
    let swept = run_sweep(&app(&pool), &config(), london(date, 7, 30))
        .await
        .expect("sweep");
    assert_eq!(swept.occurrences, 0, "{swept:?}");
}

fn router(pool: PgPool) -> axum::Router {
    crate::app::Router::new()
        .merge(crate::routes::journeys::router())
        .with_state(crate::test_support::inert_app(pool))
}

async fn call(
    router: &axum::Router,
    method: &str,
    uri: &str,
    token: &str,
    body: Option<Value>,
) -> (StatusCode, Value) {
    let builder = Request::builder()
        .method(method)
        .uri(uri)
        .header(header::COOKIE, format!("distant_signal_session={token}"));
    let request = match body {
        Some(body) => builder
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(body.to_string())),
        None => builder.body(Body::empty()),
    }
    .expect("request");
    let response = router.clone().oneshot(request).await.expect("oneshot");
    let status = response.status();
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .expect("body");
    let value = serde_json::from_slice(&bytes)
        .unwrap_or_else(|_| Value::String(String::from_utf8_lossy(&bytes).to_string()));
    (status, value)
}

#[tokio::test]
#[ignore = "requires a live database: DATABASE_URL"]
async fn accepting_a_suggestion_saves_the_users_pick_which_the_sweep_never_replaces() {
    let pool = connect().await;
    let _cleanup = cleanup(&pool).await;
    seed_timetable(&pool, DATE).await;
    let token = seed_user(&pool).await;
    let date = day(DATE);
    let evening = evening_before(date);
    let _now = crate::routes::pin_london_now_for_tests(evening);
    let journey = occurrence(
        &pool,
        "manual",
        "depart_after",
        "07:45",
        ("RG0002", "08:12", "SW"),
        date,
    )
    .await;
    run_sweep(&app(&pool), &config(), evening)
        .await
        .expect("sweep");
    let router = router(pool.clone());

    // The owner sees the plan on the journey page.
    let (status, detail) = call(
        &router,
        "GET",
        &format!("/Journeys/{journey}"),
        &token,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{detail}");
    let plan = &detail["regularPlan"];
    assert_eq!(plan["status"], "suggested", "{detail}");
    assert_eq!(plan["reason"], "usual", "{detail}");
    assert_eq!(plan["choice"]["legs"][0]["trainUid"], "RG0002", "{detail}");
    let planned_at = plan["plannedAt"].clone();

    // A stale read is refused.
    let (status, body) = call(
        &router,
        "POST",
        &format!("/Journeys/{journey}/regular-plan/accept"),
        &token,
        Some(serde_json::json!({"index": 1, "plannedAt": "2099-01-01T00:00:00Z"})),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");

    // Picking the first alternative, RG0001.
    let (status, body) = call(
        &router,
        "POST",
        &format!("/Journeys/{journey}/regular-plan/accept"),
        &token,
        Some(serde_json::json!({"index": 1, "plannedAt": planned_at})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["revisionNo"], 1, "{body}");
    assert_eq!(
        legs_of(&pool, journey).await,
        [(Some("RG0001".to_string()), "manual".to_string())]
    );
    let (status, plan) = plan_of(&pool, journey).await;
    assert_eq!(status.as_deref(), Some("committed"));
    assert_eq!(plan["acceptedIndex"], 1, "{plan}");

    // The morning check never replaces the owner's pick.
    let swept = run_sweep(&app(&pool), &config(), london(date, 5, 30))
        .await
        .expect("sweep");
    assert_eq!(swept.occurrences, 0, "{swept:?}");
    assert_eq!(
        legs_of(&pool, journey).await,
        [(Some("RG0001".to_string()), "manual".to_string())]
    );
}

/// A station board read for the train `uid` on `date`: live data.
async fn board(pool: &PgPool, uid: &str, date: &str) {
    exec(
        &ds_store::test_support::schedule_fixture_pool(pool).await,
        &format!(
            "INSERT INTO tracked_stop_boards (train_uid, service_date, crs, polled_at, departures) \
             VALUES ('{uid}', '{date}', 'ZPA', now(), '[]')"
        ),
    )
    .await;
}

/// An option accepted once the train before it has live data keeps that plan,
/// and the day can still be planned: another option is accepted after it, and
/// the sweep leaves the owner's pick alone.
#[tokio::test]
#[ignore = "requires a live database: DATABASE_URL"]
async fn an_option_accepted_on_the_day_keeps_the_plan_before_it() {
    let pool = connect().await;
    let _cleanup = cleanup(&pool).await;
    seed_timetable(&pool, DATE).await;
    let token = seed_user(&pool).await;
    let date = day(DATE);
    let _now = crate::routes::pin_london_now_for_tests(london(date, 6, 0));
    let usual = ("RG0002", "08:12", "SW");
    let journey = occurrence(&pool, "auto", "depart_after", "07:45", usual, date).await;
    run_sweep(&app(&pool), &config(), evening_before(date))
        .await
        .expect("sweep");
    board(&pool, "RG0002", DATE).await;
    let router = router(pool.clone());
    let uri = format!("/Journeys/{journey}");
    let mut trains = vec![(1, Some("RG0002".to_string()))];
    for (index, revision_no) in [(1, 2), (2, 3)] {
        let (_, detail) = call(&router, "GET", &uri, &token, None).await;
        let (status, body) = call(
            &router,
            "POST",
            &format!("{uri}/regular-plan/accept"),
            &token,
            Some(serde_json::json!({
                "index": index, "plannedAt": detail["regularPlan"]["plannedAt"]
            })),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["revisionNo"], revision_no, "{body}");
        trains.push((revision_no, legs_of(&pool, journey).await[0].0.clone()));
    }
    assert_eq!(revisions_of(&pool, journey).await, trains);
    assert!(
        trains[1] != trains[2] && trains[0].1 != trains[1].1,
        "{trains:?}"
    );

    publish(
        &ds_store::test_support::schedule_fixture_pool(&pool).await,
        "ON-THE-DAY",
    )
    .await;
    let swept = run_sweep(&app(&pool), &config(), london(date, 6, 10))
        .await
        .expect("sweep");
    assert_eq!(swept.occurrences, 0, "{swept:?}");
}

/// A leg its owner adds on the day keeps the plan before it and doesn't stop
/// the sweep, which keeps the plan it replaces as well, and says that the
/// change is ours. A train it only takes off is kept too.
#[tokio::test]
#[ignore = "requires a live database: DATABASE_URL"]
async fn the_sweep_still_plans_a_day_with_a_kept_plan_and_keeps_its_own() {
    let pool = connect().await;
    for (gone, expected) in [
        (&["RG0002"][..], Some("RG0001")),
        (&["RG0001", "RG0002", "RG0003", "RG0004"][..], None),
    ] {
        let _cleanup = cleanup(&pool).await;
        seed_timetable(&pool, STP_DATE).await;
        // A train the other way: the day stays published without the rest.
        let owner = ds_store::test_support::schedule_fixture_pool(&pool).await;
        for sql in [
            "INSERT INTO schedule_calling_points_full \
                 (service_date, uid, seq, tiploc, kind, booked_departure, public_departure, \
                  booked_arrival, public_arrival, day_offset, can_board, can_alight) VALUES \
             ('2099-07-14', 'RG0009', 1, 'RGTSTB', 'origin', '09:00', '09:00', NULL, NULL, 0, TRUE, TRUE), \
             ('2099-07-14', 'RG0009', 2, 'RGTSTA', 'terminate', NULL, NULL, '09:30', '09:30', 0, TRUE, TRUE)",
            "INSERT INTO schedule_destination_departures \
                 (service_date, destination_crs, scheduled, train_uid, origin_crs, \
                  destination_arrival, operator_atoc, public_departure, public_destination_arrival) \
             VALUES ('2099-07-14', 'ZPA', '09:00', 'RG0009', 'ZPB', '09:30', 'SW', '09:00', '09:30')",
        ] {
            exec(&owner, sql).await;
        }
        seed_user(&pool).await;
        let (owner, _publishes) = publisher(&pool).await;
        let date = day(STP_DATE);
        let _now = crate::routes::pin_london_now_for_tests(london(date, 5, 5));
        let usual = ("RG0002", "08:12", "SW");
        let journey = occurrence(&pool, "auto", "depart_after", "07:45", usual, date).await;
        run_sweep(&app(&pool), &config(), evening_before(date))
            .await
            .expect("sweep");
        board(&pool, "RG0002", STP_DATE).await;
        let first = leg_ids(&pool, journey).await[0];
        let ride = bus("Home", "Regular A", london(date, 7, 20));
        add_leg(&pool, journey, &ride, Some(first)).await;
        assert_eq!(
            revisions_of(&pool, journey).await,
            [
                (1, Some("RG0002".to_string())),
                (2, None),
                (2, Some("RG0002".to_string()))
            ]
        );

        for uid in gone {
            withdraw(&owner, uid).await;
        }
        let swept = run_sweep(&app(&pool), &config(), london(date, 5, 20))
            .await
            .expect("sweep");
        assert_eq!(swept.occurrences, 1, "{swept:?}");
        assert_eq!(
            revisions_of(&pool, journey).await[3..],
            [(3, None), (3, expected.map(str::to_string))],
            "{swept:?}"
        );
        let latest = &journey_revisions::list_revisions(&pool, journey)
            .await
            .expect("revisions")[0];
        assert_eq!(
            (
                latest.reason.as_str(),
                latest.cause.as_deref(),
                latest.actor.as_str()
            ),
            ("auto_shift", None, "system")
        );
    }
}

/// Moves `journey` to a tram on `date`, as its owner.
async fn move_to_a_tram(pool: &PgPool, token: &str, journey: i64, date: NaiveDate) {
    let (status, body) = call(
        &router(pool.clone()),
        "POST",
        &format!("/Journeys/{journey}/move"),
        token,
        Some(serde_json::json!({"legs": [{
            "kind": "untracked", "transitMode": "tram", "originName": "Regular A",
            "destinationName": "Regular B", "plannedDeparture": london(date, 8, 0),
            "plannedArrival": london(date, 8, 30)
        }]})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
}

async fn kinds_of(pool: &PgPool, journey: i64) -> Vec<String> {
    sqlx::query_scalar("SELECT kind FROM journey_legs WHERE journey_id = $1 ORDER BY leg_order")
        .bind(journey)
        .fetch_all(pool)
        .await
        .expect("read kinds")
}

/// A day its owner moved to a way with no train is theirs, as one with a
/// train they picked is: the sweep, a pause and time away leave it alone
/// (DS-1217).
#[tokio::test]
#[ignore = "requires a live database: DATABASE_URL"]
async fn a_day_moved_to_a_tram_stays_moved() {
    let pool = connect().await;
    let _cleanup = cleanup(&pool).await;
    seed_timetable(&pool, DATE).await;
    let token = seed_user(&pool).await;
    let date = day(DATE);
    let evening = evening_before(date);
    let _now = crate::routes::pin_london_now_for_tests(evening);
    for mode in ["auto", "manual"] {
        let usual = ("RG0002", "08:12", "SW");
        let journey = occurrence(&pool, mode, "depart_after", "07:45", usual, date).await;
        let swept = run_sweep(&app(&pool), &config(), evening)
            .await
            .expect("sweep");
        assert_eq!(swept.occurrences, 1, "{mode}: {swept:?}");

        move_to_a_tram(&pool, &token, journey, date).await;
        // Before a journey starts its booked plan is the plan as it stands,
        // and is served as before.
        let revisions = journey_revisions::list_revisions(&pool, journey)
            .await
            .expect("revisions");
        assert_eq!(revisions.len(), 1, "{mode}");
        assert_eq!(
            (revisions[0].reason.as_str(), &revisions[0].cause),
            ("booked", &None),
            "{mode}"
        );

        for now in [evening + Duration::minutes(5), london(date, 5, 10)] {
            let swept = run_sweep(&app(&pool), &config(), now).await.expect("sweep");
            assert_eq!(swept.occurrences, 0, "{mode}: {swept:?}");
        }
        assert_eq!(kinds_of(&pool, journey).await, ["untracked"], "{mode}");
        assert_eq!(plan_of(&pool, journey).await, (None, Value::Null), "{mode}");

        let template: i64 =
            sqlx::query_scalar("SELECT source_template_id FROM journeys WHERE id = $1")
                .bind(journey)
                .fetch_one(&pool)
                .await
                .expect("template");
        let paused = regular_journeys::set_active(&pool, template, USER, false, evening)
            .await
            .expect("pause")
            .expect("template exists");
        assert!(paused.deleted_journey_ids.is_empty(), "{mode}");
    }
}

/// A move made while the sweep plans the day wins.
#[tokio::test]
#[ignore = "requires a live database: DATABASE_URL"]
async fn a_move_while_the_sweep_plans_the_day_is_kept() {
    let pool = connect().await;
    let _cleanup = cleanup(&pool).await;
    seed_timetable(&pool, DATE).await;
    let token = seed_user(&pool).await;
    let date = day(DATE);
    let evening = evening_before(date);
    let _now = crate::routes::pin_london_now_for_tests(evening);
    let marker = crate::routes::trips::schedule_marker(&pool)
        .await
        .expect("marker");
    for mode in ["auto", "manual"] {
        let usual = ("RG0002", "08:12", "SW");
        let journey = occurrence(&pool, mode, "depart_after", "07:45", usual, date).await;
        let read: Vec<Candidate> = sqlx::query_as(&candidates_sql())
            .bind(evening)
            .bind(regular_journeys::london_date(evening))
            .bind(&marker)
            .bind(5)
            .bind(200_i64)
            .fetch_all(&pool)
            .await
            .expect("candidates");
        let candidate = read
            .iter()
            .find(|candidate| candidate.journey_id == journey)
            .expect("the day is due");

        move_to_a_tram(&pool, &token, journey, date).await;
        let outcome = plan_occurrence(&app(&pool), candidate, &marker, evening)
            .await
            .expect("plan");
        assert_eq!(outcome, Outcome::Skipped, "{mode}");
        assert_eq!(kinds_of(&pool, journey).await, ["untracked"], "{mode}");
        assert_eq!(plan_of(&pool, journey).await, (None, Value::Null), "{mode}");
    }
}

/// A move holds the journey when a pause has already found the day unchanged,
/// and when the sweep has nothing to decide for it: both look again once the
/// move is done.
#[tokio::test]
#[ignore = "requires a live database: DATABASE_URL"]
async fn a_move_under_way_is_kept_by_a_pause_and_by_a_pending_day() {
    let pool = connect().await;
    let _cleanup = cleanup(&pool).await;
    seed_timetable(&pool, DATE).await;
    seed_user(&pool).await;
    let date = day(DATE);
    let evening = evening_before(date);
    let usual = ("RG0002", "08:12", "SW");
    let journey = occurrence(&pool, "auto", "depart_after", "07:45", usual, date).await;
    let template: i64 = sqlx::query_scalar("SELECT source_template_id FROM journeys WHERE id = $1")
        .bind(journey)
        .fetch_one(&pool)
        .await
        .expect("template");
    let candidate = Candidate {
        journey_id: journey,
        user_id: USER.to_string(),
        service_date: date,
        default_match_mode: "auto".to_string(),
        origin_crs: "ZPA".to_string(),
        destination_crs: "ZPB".to_string(),
        target_kind: "depart_after".to_string(),
        target_time: "07:45".parse().expect("time"),
        target_day_offset: 0,
        plan_options: None,
        usual_itinerary: None,
        template_itinerary: None,
        regular_plan_status: None,
        regular_planned_at: None,
        only_withdrawn: false,
        has_withdrawn: false,
    };

    // As a move does before it commits.
    let moving = async || {
        let mut tx = pool.begin().await.expect("begin");
        sqlx::query("SELECT id FROM journeys WHERE id = $1 FOR UPDATE")
            .bind(journey)
            .execute(&mut *tx)
            .await
            .expect("lock");
        journey_revisions::mark_owner_planned(&mut tx, journey)
            .await
            .expect("mark");
        tx
    };
    let app = app(&pool);
    let tx = moving().await;
    let (pending, ()) = tokio::join!(mark_pending(&app, &candidate, "m", evening), async {
        wait_for_lock_waiters(&pool, 1).await;
        tx.commit().await.expect("commit");
    });
    pending.expect("pending");
    assert_eq!(plan_of(&pool, journey).await.0, None);

    exec(
        &pool,
        &format!("UPDATE journey_revisions SET cause = NULL WHERE journey_id = {journey}"),
    )
    .await;
    let tx = moving().await;
    let (paused, ()) = tokio::join!(
        regular_journeys::set_active(&pool, template, USER, false, evening),
        async {
            wait_for_lock_waiters(&pool, 1).await;
            tx.commit().await.expect("commit");
        }
    );
    let paused = paused.expect("pause").expect("template exists");
    assert!(paused.deleted_journey_ids.is_empty(), "{paused:?}");
    assert_eq!(legs_of(&pool, journey).await.len(), 1);
}

/// The sweep's commit, an accepted suggestion and a move don't wait for the
/// regular journey, which a pause holds while it waits for the day: Postgres
/// checks the day's reference to it on a second update in one transaction
/// (DS-1233).
#[tokio::test]
#[ignore = "requires a live database: DATABASE_URL"]
async fn a_days_new_legs_do_not_wait_for_the_regular_journey() {
    let pool = connect().await;
    let _cleanup = cleanup(&pool).await;
    seed_timetable(&pool, DATE).await;
    let token = seed_user(&pool).await;
    let date = day(DATE);
    let evening = evening_before(date);
    let _now = crate::routes::pin_london_now_for_tests(evening);
    let app = app(&pool);
    for how in ["sweep", "accept", "move"] {
        let mode = if how == "sweep" { "auto" } else { "manual" };
        let usual = ("RG0002", "08:12", "SW");
        let journey = occurrence(&pool, mode, "depart_after", "07:45", usual, date).await;
        if how != "sweep" {
            run_sweep(&app, &config(), evening).await.expect("sweep");
        }
        let mut pause = pool.begin().await.expect("begin");
        sqlx::query("SELECT id FROM journey_templates WHERE user_id = $1 FOR UPDATE")
            .bind(USER)
            .execute(&mut *pause)
            .await
            .expect("hold the regular journey");
        let change = async {
            match how {
                "sweep" => {
                    let swept = run_sweep(&app, &config(), evening).await.expect("sweep");
                    assert_eq!(swept.committed, 1, "{swept:?}");
                }
                "accept" => {
                    let router = router(pool.clone());
                    let uri = format!("/Journeys/{journey}");
                    let (_, detail) = call(&router, "GET", &uri, &token, None).await;
                    let (status, body) = call(
                        &router,
                        "POST",
                        &format!("{uri}/regular-plan/accept"),
                        &token,
                        Some(serde_json::json!({
                            "index": 0,
                            "plannedAt": detail["regularPlan"]["plannedAt"]
                        })),
                    )
                    .await;
                    assert_eq!(status, StatusCode::OK, "{body}");
                }
                _ => move_to_a_tram(&pool, &token, journey, date).await,
            }
        };
        assert!(
            tokio::time::timeout(StdDuration::from_secs(10), change)
                .await
                .is_ok(),
            "the {how} waited for the regular journey"
        );
        pause.rollback().await.expect("rollback");
    }
}

/// Takes a journey's revisions away, as for one an older release made.
async fn delete_revisions(pool: &PgPool, journey: i64) {
    sqlx::query("DELETE FROM journey_revisions WHERE journey_id = $1")
        .bind(journey)
        .execute(pool)
        .await
        .expect("delete revisions");
}

/// The trains of each revision, in order: `(revision_no, train UID)`.
async fn revisions_of(pool: &PgPool, journey: i64) -> Vec<(i32, Option<String>)> {
    sqlx::query_as(
        "SELECT r.revision_no, l.train_uid FROM journey_revisions r \
         JOIN journey_revision_legs l ON l.revision_id = r.id \
         WHERE r.journey_id = $1 ORDER BY r.revision_no, l.position",
    )
    .bind(journey)
    .fetch_all(pool)
    .await
    .expect("read revisions")
}

#[tokio::test]
#[ignore = "requires a live database: DATABASE_URL"]
async fn auto_mode_commits_a_journey_with_no_revision() {
    let pool = connect().await;
    let _cleanup = cleanup(&pool).await;
    seed_timetable(&pool, DATE).await;
    seed_user(&pool).await;
    let date = day(DATE);
    let usual = ("RG0002", "08:12", "SW");
    let journey = occurrence(&pool, "auto", "depart_after", "07:45", usual, date).await;
    delete_revisions(&pool, journey).await;

    let swept = run_sweep(&app(&pool), &config(), evening_before(date))
        .await
        .expect("sweep");
    assert_eq!(swept.committed, 1, "{swept:?}");
    assert_eq!(
        revisions_of(&pool, journey).await,
        [(1, Some("RG0002".to_string()))]
    );
}

#[tokio::test]
#[ignore = "requires a live database: DATABASE_URL"]
async fn a_suggestion_is_accepted_on_a_journey_with_no_revision() {
    let pool = connect().await;
    let _cleanup = cleanup(&pool).await;
    seed_timetable(&pool, DATE).await;
    let token = seed_user(&pool).await;
    let date = day(DATE);
    let evening = evening_before(date);
    let _now = crate::routes::pin_london_now_for_tests(evening);
    let usual = ("RG0002", "08:12", "SW");
    let journey = occurrence(&pool, "manual", "depart_after", "07:45", usual, date).await;
    run_sweep(&app(&pool), &config(), evening)
        .await
        .expect("sweep");
    let router = router(pool.clone());
    let uri = format!("/Journeys/{journey}");
    let (_, detail) = call(&router, "GET", &uri, &token, None).await;
    let planned_at = detail["regularPlan"]["plannedAt"].clone();
    delete_revisions(&pool, journey).await;

    let (status, body) = call(
        &router,
        "POST",
        &format!("/Journeys/{journey}/regular-plan/accept"),
        &token,
        Some(serde_json::json!({"index": 1, "plannedAt": planned_at})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["revisionNo"], 1, "{body}");
    assert_eq!(
        revisions_of(&pool, journey).await,
        [(1, Some("RG0001".to_string()))]
    );
}

/// The sweep's planning slot is its own: with the break sweep's slot and
/// every user's held, it still plans.
#[tokio::test]
#[ignore = "requires a live database: DATABASE_URL"]
async fn the_sweeps_slot_is_not_the_break_sweeps_or_a_users() {
    let pool = connect().await;
    let _cleanup = cleanup(&pool).await;
    seed_timetable(&pool, DATE).await;
    let _break_slot = crate::routes::trips::hold_break_sweep_slot().await;
    let _user_slots = crate::routes::trips::hold_request_slots().await;
    let query = ReplanQuery::depart_after(
        "ZPA".to_string(),
        "ZPB".to_string(),
        day(DATE),
        7 * 60 + 45,
        "options",
        2,
        None,
    );
    let plan = tokio::time::timeout(
        StdDuration::from_secs(60),
        crate::routes::trips::plan_for_journey(&app(&pool), &query, ReplanSlot::Regular),
    )
    .await
    .expect("the regular slot is free")
    .expect("plan")
    .expect("a timetable for the day");
    assert!(!plan.is_empty());
    // The break sweep's slot really is held.
    assert!(
        tokio::time::timeout(
            StdDuration::from_millis(200),
            crate::routes::trips::plan_for_journey(&app(&pool), &query, ReplanSlot::Sweep),
        )
        .await
        .is_err()
    );
}

async fn connect() -> PgPool {
    ds_store::test_support::connect().await
}

/// Regular journeys R3: on a weekday with a different time, the sweep plans
/// that day's target and prefers that day's usual train; a template whose
/// different time is on another weekday plans its own.
#[tokio::test]
#[ignore = "requires a live database: DATABASE_URL"]
async fn a_different_time_that_day_plans_the_days_own_target_and_usual_train() {
    use chrono::Datelike;

    let pool = connect().await;
    let _cleanup = cleanup(&pool).await;
    seed_timetable(&pool, DATE).await;
    seed_user(&pool).await;
    let date = day(DATE);
    let weekday = i16::try_from(date.weekday().number_from_monday()).expect("weekday");
    let other_weekday = weekday % 7 + 1;
    // Both usually take RG0002 (08:12) after 07:45; on their different
    // day, RG0004 (08:40) after 08:30.
    let today_override = occurrence(
        &pool,
        "manual",
        "depart_after",
        "07:45",
        ("RG0002", "08:12", "SW"),
        date,
    )
    .await;
    let other_override = occurrence(
        &pool,
        "manual",
        "depart_after",
        "07:45",
        ("RG0002", "08:12", "SW"),
        date,
    )
    .await;
    for (journey, override_weekday) in [(today_override, weekday), (other_override, other_weekday)]
    {
        let template: i64 =
            sqlx::query_scalar("SELECT source_template_id FROM journeys WHERE id = $1")
                .bind(journey)
                .fetch_one(&pool)
                .await
                .expect("template");
        let itinerary: UsualItinerary = serde_json::from_value(serde_json::json!({
            "legs": [{
                "kind": "train", "trainUid": "RG0004", "atocCode": "SW",
                "originCrs": "ZPA", "destinationCrs": "ZPB", "departs": "08:40"
            }]
        }))
        .expect("itinerary");
        let mut conn = pool.acquire().await.expect("connection");
        crate::data::day_overrides::store(
            &mut conn,
            template,
            &[crate::data::day_overrides::DayOverrideRequest {
                weekday: override_weekday,
                target: TemplateTarget {
                    kind: "depart_after".to_string(),
                    time: "08:30".parse().expect("time"),
                    day_offset: 0,
                },
                usual_itinerary: itinerary,
            }],
        )
        .await
        .expect("store the override");
    }

    let swept = run_sweep(&app(&pool), &config(), evening_before(date))
        .await
        .expect("sweep");
    assert_eq!(swept.suggested, 2, "{swept:?}");
    let (_, plan) = plan_of(&pool, today_override).await;
    assert_eq!(plan["reason"], "usual", "{plan}");
    assert_eq!(chosen_uid(&plan), "RG0004", "{plan}");
    // RG0004 is the only train after 08:30: no alternatives.
    assert_eq!(plan["alternatives"], serde_json::json!([]), "{plan}");
    let (_, plan) = plan_of(&pool, other_override).await;
    assert_eq!(plan["reason"], "usual", "{plan}");
    assert_eq!(chosen_uid(&plan), "RG0002", "{plan}");
}

/// A bus from `from` to `to`, leaving at `departs` and taking ten minutes.
fn bus(from: &str, to: &str, departs: DateTime<Utc>) -> journeys::UntrackedLeg {
    journeys::UntrackedLeg {
        transit_mode: "bus".to_string(),
        origin_place: Some(from.to_string()),
        destination_place: Some(to.to_string()),
        line_name: None,
        planned_departure: departs,
        planned_arrival: departs + Duration::minutes(10),
        origin_stop_id: None,
        destination_stop_id: None,
        timetable: None,
    }
}

/// Adds `leg` to the journey as its owner, before `before` or at the end.
async fn add_leg(
    pool: &PgPool,
    journey: i64,
    leg: &journeys::UntrackedLeg,
    before: Option<i64>,
) -> i64 {
    use crate::data::journeys::{AddLegOutcome, add_untracked_leg_to_journey_at};
    let mut tx = pool.begin().await.expect("begin");
    let added = add_untracked_leg_to_journey_at(&mut tx, journey, USER, leg, before)
        .await
        .expect("add a leg");
    let AddLegOutcome::Added(leg_id) = added else {
        panic!("not added: {added:?}");
    };
    tx.commit().await.expect("commit");
    leg_id
}

async fn leg_ids(pool: &PgPool, journey: i64) -> Vec<i64> {
    sqlx::query_scalar("SELECT id FROM journey_legs WHERE journey_id = $1 ORDER BY leg_order")
        .bind(journey)
        .fetch_all(pool)
        .await
        .expect("read leg ids")
}

const USUAL: (&str, &str, &str) = ("RG0002", "08:12", "SW");

fn auto(uid: &str) -> (Option<String>, String) {
    (Some(uid.to_string()), "auto".to_string())
}

/// The `(train UID, match_mode)` of a leg with no train to track.
fn untracked() -> (Option<String>, String) {
    (None, "manual".to_string())
}

/// Buses the owner added before and after the day's train stay there when the
/// sweep finds the train, and when it finds another (DS-1226).
#[tokio::test]
#[ignore = "requires a live database: DATABASE_URL"]
async fn legs_added_to_a_day_stay_when_the_sweep_plans_it() {
    let pool = connect().await;
    let _cleanup = cleanup(&pool).await;
    seed_timetable(&pool, STP_DATE).await;
    seed_user(&pool).await;
    let owner = ds_store::test_support::schedule_fixture_pool(&pool).await;
    let _publishes = FixtureCleanup::new(
        &owner,
        [
            "DELETE FROM schedule_reference_publishes WHERE delivery LIKE 'TEST-REGULAR-PLAN-%'"
                .to_string(),
        ],
    )
    .await;
    let date = day(STP_DATE);
    let journey = occurrence(&pool, "auto", "depart_after", "07:45", USUAL, date).await;
    let first = leg_ids(&pool, journey).await[0];
    let there = bus("Home", "Regular A", london(date, 7, 20));
    let there = add_leg(&pool, journey, &there, Some(first)).await;
    let away = bus("Regular B", "Work", london(date, 8, 50));
    let away = add_leg(&pool, journey, &away, None).await;

    let sweep =
        async |now: DateTime<Utc>| run_sweep(&app(&pool), &config(), now).await.expect("sweep");
    let swept = sweep(evening_before(date)).await;
    assert_eq!(swept.committed, 1, "{swept:?}");
    assert_eq!(
        legs_of(&pool, journey).await,
        [untracked(), auto("RG0002"), untracked()]
    );
    let ids = leg_ids(&pool, journey).await;
    assert_eq!((ids[0], ids[2]), (there, away));
    // The booked plan has them all, in order.
    assert_eq!(
        revisions_of(&pool, journey).await,
        [(1, None), (1, Some("RG0002".to_string())), (1, None)]
    );

    let swept = sweep(london(date, 5, 10)).await;
    assert_eq!((swept.occurrences, swept.kept), (1, 1), "{swept:?}");
    assert_eq!(leg_ids(&pool, journey).await, ids);

    cancel_the_usual_train(&owner).await;
    let swept = sweep(london(date, 5, 20)).await;
    assert_eq!(swept.committed, 1, "{swept:?}");
    assert_eq!(
        legs_of(&pool, journey).await,
        [untracked(), auto("RG0001"), untracked()]
    );
    let ids = leg_ids(&pool, journey).await;
    assert_eq!((ids[0], ids[2]), (there, away));
}

/// A leg added while the sweep plans the day stays too.
#[tokio::test]
#[ignore = "requires a live database: DATABASE_URL"]
async fn a_leg_added_during_the_sweep_stays() {
    let pool = connect().await;
    let _cleanup = cleanup(&pool).await;
    seed_timetable(&pool, DATE).await;
    seed_user(&pool).await;
    let date = day(DATE);
    let evening = evening_before(date);
    let marker = crate::routes::trips::schedule_marker(&pool)
        .await
        .expect("marker");
    let journey = occurrence(&pool, "auto", "depart_after", "07:45", USUAL, date).await;
    let read: Vec<Candidate> = sqlx::query_as(&candidates_sql())
        .bind(evening)
        .bind(regular_journeys::london_date(evening))
        .bind(&marker)
        .bind(5)
        .bind(200_i64)
        .fetch_all(&pool)
        .await
        .expect("candidates");
    let candidate = read
        .iter()
        .find(|candidate| candidate.journey_id == journey)
        .expect("the day is due");
    let away = bus("Regular B", "Work", london(date, 8, 50));
    let away = add_leg(&pool, journey, &away, None).await;
    let outcome = plan_occurrence(&app(&pool), candidate, &marker, evening)
        .await
        .expect("plan");
    assert_eq!(outcome, Outcome::Committed);
    assert_eq!(legs_of(&pool, journey).await, [auto("RG0002"), untracked()]);
    assert_eq!(leg_ids(&pool, journey).await[1], away);
}

/// Two more trains on `date`, with a change: RG7001 from ZPA at 08:00 to ZPX
/// at 08:10, and RG7002 on from there at 08:20 to ZPB at 08:35. They are the
/// usual ones of [`two_train_occurrence`].
async fn seed_change(pool: &PgPool, date: &str) {
    exec(
        pool,
        "INSERT INTO tiploc_crs (tiploc, crs, station_name, stanox, source_sequence) \
         VALUES ('RGTSTX', 'ZPX', 'Regular X', 'RGX', 1) ON CONFLICT DO NOTHING",
    )
    .await;
    for (uid, from, to, dep, arr) in [
        ("RG7001", "A", "X", "08:00", "08:10"),
        ("RG7002", "X", "B", "08:20", "08:35"),
    ] {
        exec(
            pool,
            &format!(
                "INSERT INTO schedule_calling_points_full \
                     (service_date, uid, seq, tiploc, kind, booked_departure, public_departure, \
                      booked_arrival, public_arrival, day_offset, can_board, can_alight) VALUES \
                 ('{date}', '{uid}', 1, 'RGTST{from}', 'origin', '{dep}', '{dep}', NULL, NULL, 0, TRUE, TRUE), \
                 ('{date}', '{uid}', 2, 'RGTST{to}', 'terminate', NULL, NULL, '{arr}', '{arr}', 0, TRUE, TRUE)"
            ),
        )
        .await;
        exec(
            pool,
            &format!(
                "INSERT INTO schedule_destination_departures \
                     (service_date, destination_crs, scheduled, train_uid, origin_crs, \
                      destination_arrival, operator_atoc, public_departure, \
                      public_destination_arrival) \
                 VALUES ('{date}', 'ZP{to}', '{dep}', '{uid}', 'ZP{from}', '{arr}', 'XR', \
                         '{dep}', '{arr}')"
            ),
        )
        .await;
        exec(
            pool,
            &format!(
                "INSERT INTO schedule_services (service_date, uid, mode, stp, operator_atoc) \
                 VALUES ('{date}', '{uid}', 'train', 'P', 'XR')"
            ),
        )
        .await;
    }
}

async fn delete_leg(pool: &PgPool, journey: i64, leg: i64) {
    let gone = journeys::delete_leg(pool, journey, leg, USER)
        .await
        .expect("delete a leg");
    assert_eq!(gone, Some(false));
}

/// A leg waiting for a train: what the "needs attention" push is about, with
/// the window it is sent ahead of.
async fn unmatched_windows(pool: &PgPool, journey: i64) -> Vec<(i64, Option<NaiveTime>)> {
    sqlx::query_as(
        "SELECT id, depart_after FROM journey_legs \
         WHERE journey_id = $1 AND kind = 'train' AND match_mode = 'unmatched' \
           AND train_subscription_id IS NULL AND origin_crs IS NOT NULL \
           AND destination_crs IS NOT NULL ORDER BY leg_order",
    )
    .bind(journey)
    .fetch_all(pool)
    .await
    .expect("read unmatched legs")
}

async fn subscriptions(pool: &PgPool) -> i64 {
    sqlx::query_scalar("SELECT count(*) FROM train_subscriptions WHERE user_id = $1")
        .bind(USER)
        .fetch_one(pool)
        .await
        .expect("count trains")
}

/// With one of its two trains deleted and the other withdrawn, nothing goes
/// with what is left of the day: the withdrawn train comes off it, and the
/// owner is told (DS-1226).
#[tokio::test]
#[ignore = "requires a live database: DATABASE_URL"]
async fn a_withdrawn_train_comes_off_a_day_with_a_deleted_leg() {
    let pool = connect().await;
    // Which of the two is deleted, the other, and the window it is left with.
    for (deleted, withdrawn, after) in [(0, "RG7002", "08:15:00"), (1, "RG7001", "07:55:00")] {
        let _cleanup = cleanup(&pool).await;
        seed_timetable(&pool, STP_DATE).await;
        seed_change(&pool, STP_DATE).await;
        seed_user(&pool).await;
        let (owner, _publishes) = publisher(&pool).await;
        let date = day(STP_DATE);
        let journey = two_train_occurrence(&pool, "auto", date).await;
        let sweep =
            async |now: DateTime<Utc>| run_sweep(&app(&pool), &config(), now).await.expect("sweep");
        let swept = sweep(evening_before(date)).await;
        assert_eq!(swept.committed, 1, "{swept:?}");
        assert_eq!(
            legs_of(&pool, journey).await,
            [auto("RG7001"), auto("RG7002")]
        );
        let ids = leg_ids(&pool, journey).await;
        delete_leg(&pool, journey, ids[deleted]).await;
        let left = ids[1 - deleted];
        // The train that is left still runs.
        let swept = sweep(london(date, 5, 10)).await;
        assert_eq!((swept.occurrences, swept.kept), (1, 1), "{swept:?}");
        assert_eq!(legs_of(&pool, journey).await, [auto(withdrawn)]);

        withdraw(&owner, withdrawn).await;
        let swept = sweep(london(date, 5, 20)).await;
        assert_eq!(swept.no_service, 1, "{swept:?}");
        let after: NaiveTime = after.parse().expect("time");
        assert_eq!(
            unmatched_windows(&pool, journey).await,
            [(left, Some(after))]
        );
        assert_eq!(
            plan_of(&pool, journey).await.0.as_deref(),
            Some("no_service")
        );
        assert_eq!(subscriptions(&pool).await, 0);
        assert_eq!(revisions_of(&pool, journey).await, [(1, None)]);
        // Decided until the next publish.
        let swept = sweep(london(date, 5, 25)).await;
        assert_eq!(swept.occurrences, 0, "{swept:?}");
    }
}

/// A train withdrawn after the day's plan broke comes off an edited day too,
/// and the break, about a plan that is gone, ends.
#[tokio::test]
#[ignore = "requires a live database: DATABASE_URL"]
async fn a_withdrawn_train_comes_off_an_edited_day_that_has_had_a_break() {
    let pool = connect().await;
    let _cleanup = cleanup(&pool).await;
    seed_timetable(&pool, STP_DATE).await;
    seed_user(&pool).await;
    let (owner, _publishes) = publisher(&pool).await;
    let date = day(STP_DATE);
    let journey = occurrence(&pool, "auto", "depart_after", "07:45", USUAL, date).await;
    let first = leg_ids(&pool, journey).await[0];
    let there = bus("Home", "Regular A", london(date, 7, 20));
    let there = add_leg(&pool, journey, &there, Some(first)).await;
    let sweep =
        async |now: DateTime<Utc>| run_sweep(&app(&pool), &config(), now).await.expect("sweep");
    let swept = sweep(evening_before(date)).await;
    assert_eq!(swept.committed, 1, "{swept:?}");
    let train = leg_ids(&pool, journey).await[1];
    sqlx::query(
        "INSERT INTO journey_breaks (journey_id, user_id, cause, fault, severity, \
             trigger_leg_id, break_position, fingerprint, status) \
         VALUES ($1, $2, 'connection_missed', 'operator', 1, $3, 2, 'f', 'open')",
    )
    .bind(journey)
    .bind(USER)
    .bind(train)
    .execute(&pool)
    .await
    .expect("seed break");
    let swept = sweep(london(date, 5, 10)).await;
    assert_eq!(swept.occurrences, 0, "{swept:?}");

    cancel_the_usual_train(&owner).await;
    // The target has passed by the time a break is found.
    exec(
        &pool,
        &format!(
            "UPDATE journey_templates SET target_time = '05:00' WHERE id = \
                 (SELECT source_template_id FROM journeys WHERE id = {journey})"
        ),
    )
    .await;
    let swept = sweep(london(date, 5, 20)).await;
    assert_eq!(swept.no_service, 1, "{swept:?}");
    assert_eq!(leg_ids(&pool, journey).await, [there, train]);
    let after: NaiveTime = "08:07:00".parse().expect("time");
    assert_eq!(
        unmatched_windows(&pool, journey).await,
        [(train, Some(after))]
    );
    assert_eq!(
        plan_of(&pool, journey).await.0.as_deref(),
        Some("no_service")
    );
    let status: String =
        sqlx::query_scalar("SELECT status FROM journey_breaks WHERE journey_id = $1")
            .bind(journey)
            .fetch_one(&pool)
            .await
            .expect("break");
    assert_eq!(status, "recovered");
    let swept = sweep(london(date, 5, 25)).await;
    assert_eq!(swept.occurrences, 0, "{swept:?}");
}

/// A day nobody edited whose plan broke loses a withdrawn train too, once. Not
/// one the owner knows is cancelled, nor anything they chose since the break.
#[tokio::test]
#[ignore = "requires a live database: DATABASE_URL"]
async fn a_withdrawn_train_comes_off_a_day_that_has_had_a_break() {
    let pool = connect().await;
    // The break's cause and status, why it was dismissed, whether the leg had
    // recovered since, and whether the train comes off.
    for (cause, status, why, cleared, comes_off) in [
        ("connection_missed", "open", None, false, true),
        (
            "connection_missed",
            "dismissed",
            Some("willMakeIt"),
            false,
            true,
        ),
        ("connection_missed", "recovered", None, false, true),
        ("cancelled", "dismissed", Some("other"), true, true),
        ("cancelled", "dismissed", Some("other"), false, false),
        ("cancelled", "open", None, false, false),
        (
            "connection_missed",
            "dismissed",
            Some("notTravelling"),
            false,
            false,
        ),
    ] {
        let case = format!("{cause}, {status}, {why:?}, {cleared}");
        let _cleanup = cleanup(&pool).await;
        seed_timetable(&pool, STP_DATE).await;
        seed_user(&pool).await;
        let (owner, _publishes) = publisher(&pool).await;
        let date = day(STP_DATE);
        let journey = occurrence(&pool, "auto", "depart_after", "07:45", USUAL, date).await;
        let sweep =
            async |now: DateTime<Utc>| run_sweep(&app(&pool), &config(), now).await.expect("sweep");
        let swept = sweep(evening_before(date)).await;
        assert_eq!(swept.committed, 1, "{case}: {swept:?}");
        let train = leg_ids(&pool, journey).await[0];
        sqlx::query(
            "INSERT INTO journey_breaks (journey_id, user_id, cause, fault, severity, \
                 trigger_leg_id, break_position, fingerprint, status, dismiss_reason, cleared_at) \
             VALUES ($1, $2, $3, 'operator', 1, $4, 1, 'f', $5, $6, \
                     CASE WHEN $7 THEN now() END)",
        )
        .bind(journey)
        .bind(USER)
        .bind(cause)
        .bind(train)
        .bind(status)
        .bind(why)
        .bind(cleared)
        .execute(&pool)
        .await
        .expect("seed break");
        let swept = sweep(london(date, 5, 10)).await;
        assert_eq!(swept.occurrences, 0, "{case}: it runs: {swept:?}");

        cancel_the_usual_train(&owner).await;
        let swept = sweep(london(date, 5, 20)).await;
        let after: Option<String> =
            sqlx::query_scalar("SELECT status FROM journey_breaks WHERE journey_id = $1")
                .bind(journey)
                .fetch_one(&pool)
                .await
                .expect("break");
        let (plan_status, _) = plan_of(&pool, journey).await;
        if comes_off {
            assert_eq!(swept.no_service, 1, "{case}: {swept:?}");
            let from: NaiveTime = "08:07:00".parse().expect("time");
            assert_eq!(
                unmatched_windows(&pool, journey).await,
                [(train, Some(from))],
                "{case}"
            );
            assert_eq!(plan_status.as_deref(), Some("no_service"), "{case}");
            assert_eq!(subscriptions(&pool).await, 0, "{case}");
            let ended = if status == "open" {
                "recovered"
            } else {
                status
            };
            assert_eq!(after.as_deref(), Some(ended), "{case}");
        } else {
            assert_eq!(swept.occurrences, 0, "{case}: {swept:?}");
            assert_eq!(
                legs_of(&pool, journey).await,
                [auto(USUAL.0)],
                "{case}: it stays"
            );
            assert_eq!(plan_status.as_deref(), Some("committed"), "{case}");
            assert_eq!(after.as_deref(), Some(status), "{case}");
        }
        // Told once, whatever is published next.
        withdraw(&owner, "RG0004").await;
        let swept = sweep(london(date, 5, 30)).await;
        assert_eq!(swept.occurrences, 0, "{case}: once: {swept:?}");
    }
}

/// With two trains withdrawn, a break that says one is cancelled keeps that one,
/// and stays open; the other comes off.
#[tokio::test]
#[ignore = "requires a live database: DATABASE_URL"]
async fn a_cancelled_trains_break_does_not_hide_another_withdrawn_train() {
    let pool = connect().await;
    let _cleanup = cleanup(&pool).await;
    seed_timetable(&pool, STP_DATE).await;
    seed_change(&pool, STP_DATE).await;
    seed_user(&pool).await;
    let (owner, _publishes) = publisher(&pool).await;
    let date = day(STP_DATE);
    let journey = two_train_occurrence(&pool, "auto", date).await;
    let sweep =
        async |now: DateTime<Utc>| run_sweep(&app(&pool), &config(), now).await.expect("sweep");
    let swept = sweep(evening_before(date)).await;
    assert_eq!(swept.committed, 1, "{swept:?}");
    let ids = leg_ids(&pool, journey).await;
    sqlx::query(
        "INSERT INTO journey_breaks (journey_id, user_id, cause, fault, severity, \
             trigger_leg_id, break_position, fingerprint, status) \
         VALUES ($1, $2, 'cancelled', 'operator', 3, $3, 1, 'f', 'open')",
    )
    .bind(journey)
    .bind(USER)
    .bind(ids[0])
    .execute(&pool)
    .await
    .expect("seed break");
    withdraw(&owner, "RG7001").await;
    let swept = sweep(london(date, 5, 10)).await;
    assert_eq!(swept.occurrences, 0, "{swept:?}");
    withdraw(&owner, "RG7002").await;
    let swept = sweep(london(date, 5, 20)).await;
    assert_eq!(swept.no_service, 1, "{swept:?}");
    assert_eq!(
        legs_of(&pool, journey).await,
        [auto("RG7001"), (None, "unmatched".to_string())]
    );
    let status: String =
        sqlx::query_scalar("SELECT status FROM journey_breaks WHERE journey_id = $1")
            .bind(journey)
            .fetch_one(&pool)
            .await
            .expect("break");
    assert_eq!(status, "open");
}

/// A train the owner took when the plan broke, and the plan they went back to
/// with Undo, are their choice: withdrawn or not, the sweep leaves them.
#[tokio::test]
#[ignore = "requires a live database: DATABASE_URL"]
async fn what_the_owner_chose_after_a_break_stays_when_it_is_withdrawn() {
    let pool = connect().await;
    for undone in [false, true] {
        let _cleanup = cleanup(&pool).await;
        seed_timetable(&pool, STP_DATE).await;
        let token = seed_user(&pool).await;
        let (owner, _publishes) = publisher(&pool).await;
        let date = day(STP_DATE);
        let _now = crate::routes::pin_london_now_for_tests(london(date, 5, 5));
        let journey = occurrence(&pool, "auto", "depart_after", "07:45", USUAL, date).await;
        let sweep =
            async |now: DateTime<Utc>| run_sweep(&app(&pool), &config(), now).await.expect("sweep");
        let swept = sweep(evening_before(date)).await;
        assert_eq!(swept.committed, 1, "{swept:?}");
        let train = leg_ids(&pool, journey).await[0];
        sqlx::query(
            "INSERT INTO journey_breaks (journey_id, user_id, cause, fault, severity, \
                 trigger_leg_id, break_position, fingerprint, status) \
             VALUES ($1, $2, 'connection_missed', 'operator', 1, $3, 1, 'f', 'open')",
        )
        .bind(journey)
        .bind(USER)
        .bind(train)
        .execute(&pool)
        .await
        .expect("seed break");
        let router = router(pool.clone());
        let (status, body) = call(
            &router,
            "POST",
            &format!("/Journeys/{journey}/legs/{train}/replace"),
            &token,
            Some(serde_json::json!({
                "cause": "missed",
                "legs": [{"trainUid": "RG0003", "serviceDate": STP_DATE,
                          "originCrs": "ZPA", "destinationCrs": "ZPB"}]
            })),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let mut chosen = "RG0003";
        if undone {
            let (status, body) = call(
                &router,
                "POST",
                &format!("/Journeys/{journey}/revisions/1/revert"),
                &token,
                None,
            )
            .await;
            assert_eq!(status, StatusCode::OK, "{body}");
            chosen = USUAL.0;
        }
        let legs = legs_of(&pool, journey).await;
        assert_eq!(legs.len(), 1, "{undone}: {legs:?}");
        assert_eq!(legs[0].0.as_deref(), Some(chosen), "{undone}");
        withdraw(&owner, chosen).await;
        let swept = sweep(london(date, 5, 20)).await;
        assert_eq!(swept.occurrences, 0, "{undone}: {swept:?}");
        assert_eq!(legs_of(&pool, journey).await, legs, "{undone}");
    }
}

/// Opens a break on the leg `leg`, onto which the change is missed.
async fn open_break(pool: &PgPool, journey: i64, leg: i64) {
    sqlx::query(
        "INSERT INTO journey_breaks (journey_id, user_id, cause, fault, severity, \
             trigger_leg_id, break_position, fingerprint, status) \
         VALUES ($1, $2, 'connection_missed', 'operator', 1, $3, 1, 'f', 'open')",
    )
    .bind(journey)
    .bind(USER)
    .bind(leg)
    .execute(pool)
    .await
    .expect("seed break");
}

/// After a break every change is a revision. Only one that replaced a train of
/// the day's own makes the plan its owner's: not a leg added, nor another
/// deleted.
#[tokio::test]
#[ignore = "requires a live database: DATABASE_URL"]
async fn a_revision_that_keeps_the_days_trains_does_not_hide_a_withdrawn_one() {
    let pool = connect().await;
    for (change, comes_off) in [
        ("add", true),
        ("delete", true),
        ("add and delete", true),
        ("replace the other", false),
    ] {
        let _cleanup = cleanup(&pool).await;
        seed_timetable(&pool, STP_DATE).await;
        seed_change(&pool, STP_DATE).await;
        let token = seed_user(&pool).await;
        let (owner, _publishes) = publisher(&pool).await;
        let date = day(STP_DATE);
        let _now = crate::routes::pin_london_now_for_tests(london(date, 5, 5));
        let journey = two_train_occurrence(&pool, "auto", date).await;
        let sweep =
            async |now: DateTime<Utc>| run_sweep(&app(&pool), &config(), now).await.expect("sweep");
        let swept = sweep(evening_before(date)).await;
        assert_eq!(swept.committed, 1, "{change}: {swept:?}");
        let ids = leg_ids(&pool, journey).await;
        open_break(&pool, journey, ids[1]).await;
        if change.starts_with("add") {
            let ride = bus("Home", "Regular A", london(date, 7, 20));
            add_leg(&pool, journey, &ride, Some(ids[0])).await;
        }
        if change.ends_with("delete") {
            delete_leg(&pool, journey, ids[1]).await;
        }
        if change.starts_with("replace") {
            let (status, body) = call(
                &router(pool.clone()),
                "POST",
                &format!("/Journeys/{journey}/legs/{}/replace", ids[1]),
                &token,
                Some(serde_json::json!({"cause": "choice", "legs": [{
                    "kind": "untracked", "transitMode": "tram", "originName": "Regular X",
                    "destinationName": "Regular B", "plannedDeparture": london(date, 8, 20),
                    "plannedArrival": london(date, 8, 40)
                }]})),
            )
            .await;
            assert_eq!(status, StatusCode::OK, "{body}");
        }
        assert!(revisions_of(&pool, journey).await.len() > 1, "{change}");
        let swept = sweep(london(date, 5, 10)).await;
        assert_eq!(swept.occurrences, 0, "{change}: {swept:?}");

        withdraw(&owner, "RG7001").await;
        let swept = sweep(london(date, 5, 20)).await;
        let status = plan_of(&pool, journey).await.0;
        if comes_off {
            assert_eq!(swept.no_service, 1, "{change}: {swept:?}");
            let from: NaiveTime = "07:55:00".parse().expect("time");
            assert_eq!(
                unmatched_windows(&pool, journey).await,
                [(ids[0], Some(from))],
                "{change}"
            );
            assert_eq!(status.as_deref(), Some("no_service"), "{change}");
        } else {
            assert_eq!(swept.occurrences, 0, "{change}: {swept:?}");
            assert_eq!(legs_of(&pool, journey).await[0], auto("RG7001"), "{change}");
        }
        let swept = sweep(london(date, 5, 25)).await;
        assert_eq!(swept.occurrences, 0, "{change}: once: {swept:?}");
    }
}

/// Adds a ticket to the train of the leg `leg`.
async fn add_ticket(pool: &PgPool, leg: i64) -> i64 {
    sqlx::query_scalar(
        "INSERT INTO tracked_train_tickets (tracked_train_id, user_id, source) \
         SELECT train_subscription_id, $2, 'manual' FROM journey_legs WHERE id = $1 RETURNING id",
    )
    .bind(leg)
    .bind(USER)
    .fetch_one(pool)
    .await
    .expect("add a ticket")
}

/// The train `ticket` is on.
async fn train_with(pool: &PgPool, ticket: i64) -> Option<String> {
    sqlx::query_scalar(
        "SELECT tr.train_uid FROM tracked_train_tickets t \
         LEFT JOIN train_subscriptions ts ON ts.id = t.tracked_train_id \
         LEFT JOIN trains tr ON tr.id = ts.trains_id WHERE t.id = $1",
    )
    .bind(ticket)
    .fetch_one(pool)
    .await
    .expect("the ticket is kept")
}

/// Once the target has passed the day isn't planned again, but a train
/// withdrawn then still comes off. Its ticket goes on the train its owner picks.
#[tokio::test]
#[ignore = "requires a live database: DATABASE_URL"]
async fn a_train_withdrawn_after_the_target_time_comes_off() {
    let pool = connect().await;
    let _cleanup = cleanup(&pool).await;
    seed_timetable(&pool, STP_DATE).await;
    seed_user(&pool).await;
    let (owner, _publishes) = publisher(&pool).await;
    let date = day(STP_DATE);
    let journey = occurrence(&pool, "auto", "depart_after", "07:45", USUAL, date).await;
    let sweep =
        async |now: DateTime<Utc>| run_sweep(&app(&pool), &config(), now).await.expect("sweep");
    let swept = sweep(evening_before(date)).await;
    assert_eq!(swept.committed, 1, "{swept:?}");
    let leg = leg_ids(&pool, journey).await[0];
    let ticket = add_ticket(&pool, leg).await;

    withdraw(&owner, "RG0004").await;
    let swept = sweep(london(date, 7, 50)).await;
    assert_eq!(swept.occurrences, 0, "nothing left to plan: {swept:?}");

    cancel_the_usual_train(&owner).await;
    let swept = sweep(london(date, 7, 55)).await;
    assert_eq!(swept.no_service, 1, "{swept:?}");
    let from: NaiveTime = "08:07:00".parse().expect("time");
    assert_eq!(unmatched_windows(&pool, journey).await, [(leg, Some(from))]);
    assert_eq!(train_with(&pool, ticket).await, None);
    let swept = sweep(london(date, 8, 0)).await;
    assert_eq!(swept.occurrences, 0, "{swept:?}");

    let picked = crate::data::trains::find_or_create_train(&pool, "RG0003", date)
        .await
        .expect("train");
    journeys::create_subscription_and_bind_leg(&pool, journey, leg, USER, picked)
        .await
        .expect("pick")
        .expect("the leg is theirs");
    assert_eq!(train_with(&pool, ticket).await.as_deref(), Some("RG0003"));
    let (_, plan) = plan_of(&pool, journey).await;
    assert_eq!(plan["looseTickets"], serde_json::json!([]), "{plan}");
}

/// A plan keeps to the regular journey's limit on changes, also when a way with
/// more is faster; with none that does, the day says that nothing was found. A
/// usual itinerary with more changes is still planned.
#[tokio::test]
#[ignore = "requires a live database: DATABASE_URL"]
async fn a_plan_keeps_to_the_limit_on_changes() {
    let pool = connect().await;
    let date = day(STP_DATE);
    let one = serde_json::json!([
        {"kind": "train", "trainUid": "RG9999", "atocCode": "GW", "originCrs": "ZPA",
         "destinationCrs": "ZPB", "departs": "06:00"}
    ]);
    let two = serde_json::json!([
        {"kind": "train", "trainUid": "RG9998", "atocCode": "GW", "originCrs": "ZPA",
         "destinationCrs": "ZPX", "departs": "06:00"},
        {"kind": "train", "trainUid": "RG9999", "atocCode": "GW", "originCrs": "ZPX",
         "destinationCrs": "ZPB", "departs": "06:30"}
    ]);
    // Whether direct trains run, and the first train of the plan. RG7001 is the
    // first of two.
    for (kind, time, usual, limit, direct, chosen) in [
        ("depart_after", "07:55", &one, 1, true, Some("RG7001")),
        ("depart_after", "07:55", &one, 0, true, Some("RG0003")),
        ("arrive_by", "08:36", &one, 1, true, Some("RG7001")),
        ("arrive_by", "08:36", &one, 0, true, Some("RG0001")),
        ("depart_after", "07:55", &one, 0, false, None),
        ("depart_after", "07:55", &two, 0, false, Some("RG7001")),
    ] {
        let case = format!("{kind}, {limit}, {direct}, {}", usual[0]["trainUid"]);
        let _cleanup = cleanup(&pool).await;
        seed_timetable(&pool, STP_DATE).await;
        seed_timetable(&pool, EVE_OF_STP).await;
        seed_change(&pool, STP_DATE).await;
        seed_user(&pool).await;
        let (owner, _publishes) = publisher(&pool).await;
        if !direct {
            withdraw_every_direct_train(&owner).await;
        }
        let journey = occurrence_of(&pool, "manual", kind, time, usual.clone(), date).await;
        exec(
            &pool,
            &format!(
                "UPDATE journey_templates SET plan_options = '{{\"maxChanges\": {limit}}}' \
                 WHERE user_id = '{USER}'"
            ),
        )
        .await;
        let swept = run_sweep(&app(&pool), &config(), evening_before(date))
            .await
            .expect("sweep");
        let (_, plan) = plan_of(&pool, journey).await;
        let Some(chosen) = chosen else {
            assert_eq!(swept.no_service, 1, "{case}: {swept:?} {plan}");
            assert_eq!(plan["noTrains"]["limited"], true, "{case}: {plan}");
            continue;
        };
        assert_eq!(swept.suggested, 1, "{case}: {swept:?}");
        assert_eq!(chosen_uid(&plan), chosen, "{case}: {plan}");
        if limit == 0 && direct && kind == "depart_after" {
            let alternatives = plan["alternatives"].as_array().expect("alternatives");
            assert!(!alternatives.is_empty(), "{case}: {plan}");
            for option in alternatives {
                assert_eq!(option["changeCount"], 0, "{case}: {plan}");
            }
        }
    }
}

/// Every train of [`TRAINS`] goes; one the other way still runs, so the day has
/// a timetable.
async fn withdraw_every_direct_train(owner: &PgPool) {
    for statement in [
        "UPDATE schedule_calling_points_full SET tiploc = \
             CASE tiploc WHEN 'RGTSTA' THEN 'RGTSTB' ELSE 'RGTSTA' END \
         WHERE uid = 'RG0004'",
        "UPDATE schedule_destination_departures SET origin_crs = 'ZPB', \
             destination_crs = 'ZPA' WHERE train_uid = 'RG0004'",
    ] {
        exec(
            owner,
            &format!("{statement} AND service_date = '{STP_DATE}'"),
        )
        .await;
    }
    for uid in ["RG0001", "RG0002", "RG0003"] {
        withdraw(owner, uid).await;
    }
}

/// A day nobody edited, planned at 05:10, whose timetable has no train there
/// says so, with the target and whether the search was limited. One whose
/// trains are cancelled or have left doesn't, nor one its owner edits.
#[tokio::test]
#[ignore = "requires a live database: DATABASE_URL"]
async fn a_day_says_when_the_timetable_has_no_train() {
    let pool = connect().await;
    let date = day(STP_DATE);
    let none = |limited: bool| {
        serde_json::json!({"originCrs": "ZPA", "destinationCrs": "ZPB",
                           "targetKind": "arrive_by", "targetTime": "09:00:00",
                           "limited": limited})
    };
    for (case, reason) in [
        ("withdrawn", none(false)),
        ("operators avoided", none(true)),
        ("a sleeper", Value::Null),
        ("a sleeper there too late", none(false)),
        ("no timetable the day before", Value::Null),
        ("cancelled", Value::Null),
        ("left", Value::Null),
    ] {
        let _cleanup = cleanup(&pool).await;
        seed_timetable(&pool, STP_DATE).await;
        if case != "no timetable the day before" {
            seed_timetable(&pool, EVE_OF_STP).await;
        }
        seed_user(&pool).await;
        let (owner, _publishes) = publisher(&pool).await;
        let journey = occurrence(&pool, "auto", "arrive_by", "09:00", USUAL, date).await;
        let sweep =
            async |now: DateTime<Utc>| run_sweep(&app(&pool), &config(), now).await.expect("sweep");
        let mut at = london(date, 5, 10);
        match case {
            "withdrawn" | "no timetable the day before" => {
                withdraw_every_direct_train(&owner).await;
            }
            "a sleeper" => {
                seed_sleeper(&pool, "08:45").await;
                withdraw_every_direct_train(&owner).await;
            }
            "a sleeper there too late" => {
                seed_sleeper(&pool, "09:05").await;
                withdraw_every_direct_train(&owner).await;
            }
            "operators avoided" => {
                exec(
                    &pool,
                    &format!(
                        "UPDATE journey_templates \
                         SET plan_options = '{{\"avoidOperator\": \"SW,GW\"}}' \
                         WHERE user_id = '{USER}'"
                    ),
                )
                .await;
            }
            "cancelled" => {
                for (uid, ..) in TRAINS {
                    let train = crate::data::trains::find_or_create_train(&pool, uid, date)
                        .await
                        .expect("train");
                    sqlx::query(
                        "INSERT INTO train_current_state (trains_id, status, updated_at) \
                         VALUES ($1, 'cancelled', $2)",
                    )
                    .bind(train)
                    .bind(at)
                    .execute(&pool)
                    .await
                    .expect("cancel");
                }
                publish(&owner, "cancelled").await;
            }
            _ => {
                let swept = sweep(evening_before(date)).await;
                assert_eq!(swept.committed, 1, "{case}: {swept:?}");
                assert_eq!(legs_of(&pool, journey).await, [auto("RG0002")]);
                cancel_the_usual_train(&owner).await;
                at = london(date, 8, 11);
            }
        }
        let _now = crate::routes::pin_london_now_for_tests(at);
        let swept = sweep(at).await;
        assert_eq!(swept.no_service, 1, "{case}: {swept:?}");
        let (status, plan) = plan_of(&pool, journey).await;
        assert_eq!(status.as_deref(), Some("no_service"), "{case}");
        assert_eq!(plan["noTrains"], reason, "{case}: {plan}");

        let first = leg_ids(&pool, journey).await[0];
        let ride = bus("Home", "Regular A", london(date, 8, 20));
        add_leg(&pool, journey, &ride, Some(first)).await;
        let (_, plan) = plan_of(&pool, journey).await;
        assert_eq!(plan["noTrains"], Value::Null, "{case}, edited: {plan}");
    }
}

/// A train of [`EVE_OF_STP`] from RGTSTX at 21:00, at ZPA from 07:39 to 07:43 on
/// [`STP_DATE`] and at ZPB at `arrives`.
async fn seed_sleeper(pool: &PgPool, arrives: &str) {
    for statement in [
        "INSERT INTO tiploc_crs (tiploc, crs, station_name, stanox, source_sequence) \
         VALUES ('RGTSTX', 'ZPX', 'Regular X', 'RGX', 1) ON CONFLICT DO NOTHING"
            .to_string(),
        format!(
            "INSERT INTO schedule_calling_points_full \
                 (service_date, uid, seq, tiploc, kind, booked_departure, public_departure, \
                  booked_arrival, public_arrival, day_offset, can_board, can_alight) VALUES \
             ('{EVE_OF_STP}', 'RG8001', 1, 'RGTSTX', 'origin', '21:00', '21:00', NULL, NULL, \
              0, TRUE, TRUE), \
             ('{EVE_OF_STP}', 'RG8001', 2, 'RGTSTA', 'intermediate', '07:43', '07:43', '07:39', \
              '07:39', 1, TRUE, TRUE), \
             ('{EVE_OF_STP}', 'RG8001', 3, 'RGTSTB', 'terminate', NULL, NULL, '{arrives}', \
              '{arrives}', 1, TRUE, TRUE)"
        ),
        format!(
            "INSERT INTO schedule_services (service_date, uid, mode, stp, operator_atoc) \
             VALUES ('{EVE_OF_STP}', 'RG8001', 'train', 'P', 'CS')"
        ),
    ] {
        exec(pool, &statement).await;
    }
}

/// A sleeper with more changes than the regular journey's limit is no way
/// there: the day says that there is no train, and that the search was limited.
/// One within the limit is.
#[tokio::test]
#[ignore = "requires a live database: DATABASE_URL"]
async fn a_sleeper_over_the_limit_on_changes_does_not_count() {
    let pool = connect().await;
    let date = day(STP_DATE);
    for (limit, said) in [(0, true), (1, false)] {
        let _cleanup = cleanup(&pool).await;
        seed_timetable(&pool, STP_DATE).await;
        seed_timetable(&pool, EVE_OF_STP).await;
        seed_user(&pool).await;
        let (owner, _publishes) = publisher(&pool).await;
        seed_sleeper(&pool, "08:45").await;
        // It ends at RGTSTX, for another train from there.
        for statement in [
            format!(
                "UPDATE schedule_calling_points_full SET tiploc = 'RGTSTX', \
                     booked_arrival = '08:05', public_arrival = '08:05' \
                 WHERE service_date = '{EVE_OF_STP}' AND uid = 'RG8001' AND seq = 3"
            ),
            format!(
                "UPDATE schedule_calling_points_full SET tiploc = 'RGTSTB' \
                 WHERE service_date = '{EVE_OF_STP}' AND uid = 'RG8001' AND seq = 1"
            ),
            format!(
                "INSERT INTO schedule_calling_points_full \
                     (service_date, uid, seq, tiploc, kind, booked_departure, public_departure, \
                      booked_arrival, public_arrival, day_offset, can_board, can_alight) VALUES \
                 ('{EVE_OF_STP}', 'RG8002', 1, 'RGTSTX', 'origin', '08:20', '08:20', NULL, NULL, \
                  1, TRUE, TRUE), \
                 ('{EVE_OF_STP}', 'RG8002', 2, 'RGTSTB', 'terminate', NULL, NULL, '08:45', \
                  '08:45', 1, TRUE, TRUE)"
            ),
            format!(
                "INSERT INTO schedule_services (service_date, uid, mode, stp, operator_atoc) \
                 VALUES ('{EVE_OF_STP}', 'RG8002', 'train', 'P', 'CS')"
            ),
        ] {
            exec(&pool, &statement).await;
        }
        withdraw_every_direct_train(&owner).await;
        let journey = occurrence(&pool, "auto", "arrive_by", "09:00", USUAL, date).await;
        exec(
            &pool,
            &format!(
                "UPDATE journey_templates SET plan_options = '{{\"maxChanges\": {limit}}}' \
                 WHERE user_id = '{USER}'"
            ),
        )
        .await;
        let swept = run_sweep(&app(&pool), &config(), evening_before(date))
            .await
            .expect("sweep");
        assert_eq!(swept.no_service, 1, "{limit}: {swept:?}");
        let (_, plan) = plan_of(&pool, journey).await;
        assert_eq!(plan["noTrains"].is_object(), said, "{limit}: {plan}");
        if said {
            assert_eq!(plan["noTrains"]["limited"], true, "{limit}: {plan}");
        }
    }
}

/// A day said to have no train no longer says so once a publish brings back
/// trains that have already left.
#[tokio::test]
#[ignore = "requires a live database: DATABASE_URL"]
async fn trains_that_come_back_take_the_reason_out() {
    let pool = connect().await;
    let date = day(STP_DATE);
    let _cleanup = cleanup(&pool).await;
    seed_timetable(&pool, STP_DATE).await;
    seed_timetable(&pool, EVE_OF_STP).await;
    seed_user(&pool).await;
    let (owner, _publishes) = publisher(&pool).await;
    withdraw_every_direct_train(&owner).await;
    let journey = occurrence(&pool, "auto", "arrive_by", "09:00", USUAL, date).await;
    let sweep =
        async |now: DateTime<Utc>| run_sweep(&app(&pool), &config(), now).await.expect("sweep");
    let swept = sweep(evening_before(date)).await;
    assert_eq!(swept.no_service, 1, "{swept:?}");
    let (_, plan) = plan_of(&pool, journey).await;
    assert!(plan["noTrains"].is_object(), "{plan}");

    clear_timetable(&owner).await;
    seed_timetable(&pool, STP_DATE).await;
    publish(&owner, "back").await;
    let at = london(date, 8, 20);
    let _now = crate::routes::pin_london_now_for_tests(at);
    let swept = sweep(at).await;
    assert_eq!(swept.pending, 1, "{swept:?}");
    let (status, plan) = plan_of(&pool, journey).await;
    assert_eq!(status.as_deref(), Some("no_service"), "{plan}");
    assert_eq!(plan["noTrains"], Value::Null, "{plan}");
}

/// Trains of the next date can do for a target on the next day, and those of
/// the night before for one in the small hours: a day whose own timetable has
/// none doesn't say that there are none.
#[tokio::test]
#[ignore = "requires a live database: DATABASE_URL"]
async fn a_target_another_dates_trains_can_do_for_gets_no_reason() {
    let pool = connect().await;
    let date = day(STP_DATE);
    for (kind, time, offset, said) in [
        ("depart_after", "07:45", 1, false),
        ("arrive_by", "00:30", 1, false),
        ("arrive_by", "00:30", 0, false),
        ("arrive_by", "03:59", 0, false),
        ("arrive_by", "04:00", 0, true),
    ] {
        let case = format!("{kind} {time} +{offset}");
        let _cleanup = cleanup(&pool).await;
        seed_timetable(&pool, STP_DATE).await;
        seed_timetable(&pool, EVE_OF_STP).await;
        seed_user(&pool).await;
        let (owner, _publishes) = publisher(&pool).await;
        withdraw_every_direct_train(&owner).await;
        let journey = occurrence(&pool, "auto", kind, time, USUAL, date).await;
        exec(
            &pool,
            &format!(
                "UPDATE journey_templates SET target_day_offset = {offset} \
                 WHERE user_id = '{USER}'"
            ),
        )
        .await;
        let swept = run_sweep(&app(&pool), &config(), evening_before(date))
            .await
            .expect("sweep");
        assert_eq!(swept.no_service, 1, "{case}: {swept:?}");
        let (_, plan) = plan_of(&pool, journey).await;
        assert_eq!(plan["noTrains"].is_object(), said, "{case}: {plan}");
    }
}

/// Empties [`STP_DATE`]'s timetable, for it to be seeded again.
async fn clear_timetable(owner: &PgPool) {
    for table in [
        "schedule_services",
        "schedule_calling_points_full",
        "schedule_destination_departures",
    ] {
        exec(
            owner,
            &format!("DELETE FROM {table} WHERE service_date = '{STP_DATE}'"),
        )
        .await;
    }
}

/// A second train withdrawn while the first one's ticket waits doesn't lose it.
#[tokio::test]
#[ignore = "requires a live database: DATABASE_URL"]
async fn tickets_of_two_trains_withdrawn_one_by_one_both_go_back() {
    let pool = connect().await;
    let _cleanup = cleanup(&pool).await;
    seed_timetable(&pool, STP_DATE).await;
    seed_change(&pool, STP_DATE).await;
    seed_user(&pool).await;
    let (owner, _publishes) = publisher(&pool).await;
    let date = day(STP_DATE);
    let journey = two_train_occurrence(&pool, "auto", date).await;
    let sweep =
        async |now: DateTime<Utc>| run_sweep(&app(&pool), &config(), now).await.expect("sweep");
    let swept = sweep(evening_before(date)).await;
    assert_eq!(swept.committed, 1, "{swept:?}");
    let legs = leg_ids(&pool, journey).await;
    let trains = ["RG7001", "RG7002"];
    let tickets = [
        add_ticket(&pool, legs[0]).await,
        add_ticket(&pool, legs[1]).await,
    ];
    withdraw_every_direct_train(&owner).await;
    for (index, minute) in [(0, 10), (1, 20)] {
        withdraw(&owner, trains[index]).await;
        let swept = sweep(london(date, 5, minute)).await;
        assert_eq!(swept.no_service, 1, "{index}: {swept:?}");
        assert_eq!(train_with(&pool, tickets[index]).await, None, "{index}");
    }

    clear_timetable(&owner).await;
    seed_timetable(&pool, STP_DATE).await;
    seed_change(&pool, STP_DATE).await;
    publish(&owner, "back").await;
    let swept = sweep(london(date, 5, 30)).await;
    assert_eq!(swept.committed, 1, "{swept:?}");
    assert_eq!(
        legs_of(&pool, journey).await,
        [auto(trains[0]), auto(trains[1])]
    );
    for (ticket, train) in tickets.into_iter().zip(trains) {
        assert_eq!(train_with(&pool, ticket).await.as_deref(), Some(train));
    }
}

/// Stores the day `journey` as before a `no_service` one kept `sweepLegIds`.
async fn forget_the_sweeps_legs(pool: &PgPool, journey: i64) {
    exec(
        pool,
        &format!(
            "UPDATE journeys SET regular_plan = regular_plan - 'sweepLegIds' WHERE id = {journey}"
        ),
    )
    .await;
}

/// With one of a day's two trains withdrawn and no other way there, the second
/// comes off too when it is withdrawn later: after a break, past the target
/// time, or when the only other train has left. Not once its owner replaced a
/// leg, or when the day doesn't say which legs are the sweep's.
#[tokio::test]
#[ignore = "requires a live database: DATABASE_URL"]
async fn a_second_withdrawn_train_comes_off_a_day_with_no_way_there() {
    let pool = connect().await;
    for since in [
        "a break",
        "the target time",
        "the other left",
        "a replacement",
        "a day stored before the sweep's legs were kept",
    ] {
        let _cleanup = cleanup(&pool).await;
        seed_timetable(&pool, STP_DATE).await;
        seed_change(&pool, STP_DATE).await;
        let token = seed_user(&pool).await;
        let (owner, _publishes) = publisher(&pool).await;
        let date = day(STP_DATE);
        let _now = crate::routes::pin_london_now_for_tests(london(date, 5, 5));
        let journey = two_train_occurrence(&pool, "auto", date).await;
        let sweep =
            async |now: DateTime<Utc>| run_sweep(&app(&pool), &config(), now).await.expect("sweep");
        let swept = sweep(evening_before(date)).await;
        assert_eq!(swept.committed, 1, "{since}: {swept:?}");
        let ids = leg_ids(&pool, journey).await;
        let tickets = [
            add_ticket(&pool, ids[0]).await,
            add_ticket(&pool, ids[1]).await,
        ];
        let at = if since == "the other left" {
            // RG0001 left at 07:50.
            withdraw(&owner, "RG0002").await;
            withdraw(&owner, "RG0003").await;
            london(date, 7, 55)
        } else {
            withdraw_every_direct_train(&owner).await;
            london(date, 5, 10)
        };
        withdraw(&owner, "RG7001").await;
        let swept = sweep(at).await;
        assert_eq!(swept.no_service, 1, "{since}: {swept:?}");
        let second = &legs_of(&pool, journey).await[1];
        assert_eq!(*second, auto("RG7002"), "{since}: it runs");

        match since {
            "a break" => open_break(&pool, journey, ids[1]).await,
            "the target time" => {
                exec(
                    &pool,
                    &format!(
                        "UPDATE journey_templates SET target_time = '05:00' \
                         WHERE user_id = '{USER}'"
                    ),
                )
                .await;
            }
            "a replacement" => {
                open_break(&pool, journey, ids[1]).await;
                let (status, body) = call(
                    &router(pool.clone()),
                    "POST",
                    &format!("/Journeys/{journey}/legs/{}/replace", ids[0]),
                    &token,
                    Some(serde_json::json!({
                        "cause": "choice", "throughLegId": ids[0], "legs": [{
                            "kind": "untracked", "transitMode": "tram",
                            "originName": "Regular A", "destinationName": "Regular X",
                            "plannedDeparture": london(date, 7, 50),
                            "plannedArrival": london(date, 8, 10)
                        }]
                    })),
                )
                .await;
                assert_eq!(status, StatusCode::OK, "{body}");
            }
            "the other left" => {}
            _ => {
                forget_the_sweeps_legs(&pool, journey).await;
                open_break(&pool, journey, ids[1]).await;
            }
        }
        withdraw(&owner, "RG7002").await;
        let swept = sweep(at + Duration::minutes(2)).await;
        if since == "a replacement" || since.starts_with("a day stored") {
            assert_eq!(swept.occurrences, 0, "{since}: {swept:?}");
            let second = &legs_of(&pool, journey).await[1];
            assert_eq!(*second, auto("RG7002"), "{since}");
            continue;
        }
        assert_eq!(swept.no_service, 1, "{since}: {swept:?}");
        let windows = unmatched_windows(&pool, journey).await;
        let open: Vec<i64> = windows.into_iter().map(|(leg, _)| leg).collect();
        assert_eq!(open, ids, "{since}");
        let (_, plan) = plan_of(&pool, journey).await;
        let waiting = plan["looseTickets"].as_array().map(Vec::len);
        assert_eq!(waiting, Some(2), "{since}: {plan}");
        for ticket in tickets {
            assert_eq!(train_with(&pool, ticket).await, None, "{since}");
        }
        publish(&owner, "again").await;
        let swept = sweep(at + Duration::minutes(3)).await;
        assert_eq!(swept.no_service, 0, "{since}, once: {swept:?}");
    }
}

/// A withdrawn train's ticket waits for the day's next train, and a pause keeps
/// the day meanwhile.
#[tokio::test]
#[ignore = "requires a live database: DATABASE_URL"]
async fn a_withdrawn_trains_ticket_goes_on_the_next_train() {
    let pool = connect().await;
    for paused in [false, true] {
        let _cleanup = cleanup(&pool).await;
        seed_timetable(&pool, STP_DATE).await;
        seed_user(&pool).await;
        let (owner, _publishes) = publisher(&pool).await;
        let date = day(STP_DATE);
        let journey = occurrence(&pool, "auto", "depart_after", "07:45", USUAL, date).await;
        let sweep =
            async |now: DateTime<Utc>| run_sweep(&app(&pool), &config(), now).await.expect("sweep");
        let swept = sweep(evening_before(date)).await;
        assert_eq!(swept.committed, 1, "{swept:?}");
        let ticket = add_ticket(&pool, leg_ids(&pool, journey).await[0]).await;

        withdraw_every_direct_train(&owner).await;
        let swept = sweep(london(date, 5, 10)).await;
        assert_eq!(swept.no_service, 1, "{swept:?}");
        assert_eq!(train_with(&pool, ticket).await, None);
        if paused {
            let template: i64 =
                sqlx::query_scalar("SELECT source_template_id FROM journeys WHERE id = $1")
                    .bind(journey)
                    .fetch_one(&pool)
                    .await
                    .expect("template");
            let deleted =
                regular_journeys::set_active(&pool, template, USER, false, london(date, 5, 15))
                    .await
                    .expect("pause")
                    .expect("template exists")
                    .deleted_journey_ids;
            assert!(deleted.is_empty(), "{deleted:?}");
            continue;
        }

        // They are back with the next publish.
        clear_timetable(&owner).await;
        seed_timetable(&pool, STP_DATE).await;
        publish(&owner, "back").await;
        let swept = sweep(london(date, 5, 20)).await;
        assert_eq!(swept.committed, 1, "{swept:?}");
        assert_eq!(legs_of(&pool, journey).await, [auto(USUAL.0)]);
        assert_eq!(train_with(&pool, ticket).await.as_deref(), Some(USUAL.0));
        let (_, plan) = plan_of(&pool, journey).await;
        assert_eq!(plan["looseTickets"], serde_json::json!([]), "{plan}");
    }
}

/// Departures are published before calling points: until both are there, no
/// train is withdrawn.
#[tokio::test]
#[ignore = "requires a live database: DATABASE_URL"]
async fn a_half_published_day_withdraws_no_train() {
    let pool = connect().await;
    for broken in [true, false] {
        let _cleanup = cleanup(&pool).await;
        seed_timetable(&pool, STP_DATE).await;
        seed_user(&pool).await;
        let (owner, _publishes) = publisher(&pool).await;
        let date = day(STP_DATE);
        let journey = occurrence(&pool, "auto", "depart_after", "07:45", USUAL, date).await;
        let sweep =
            async |now: DateTime<Utc>| run_sweep(&app(&pool), &config(), now).await.expect("sweep");
        let swept = sweep(evening_before(date)).await;
        assert_eq!(swept.committed, 1, "{swept:?}");
        if broken {
            let leg = leg_ids(&pool, journey).await[0];
            open_break(&pool, journey, leg).await;
        }
        exec(
            &owner,
            &format!("DELETE FROM schedule_calling_points_full WHERE service_date = '{STP_DATE}'"),
        )
        .await;
        publish(&owner, "half").await;
        let swept = sweep(london(date, 5, 10)).await;
        assert_eq!(swept.no_service, 0, "{broken}: {swept:?}");
        assert_eq!(legs_of(&pool, journey).await, [auto(USUAL.0)], "{broken}");
        assert_eq!(
            plan_of(&pool, journey).await.0.as_deref(),
            Some("committed"),
            "{broken}"
        );
    }
}

/// The sweep prefers a train the added bus reaches to the target's best.
#[tokio::test]
#[ignore = "requires a live database: DATABASE_URL"]
async fn the_sweep_prefers_a_train_the_added_bus_reaches() {
    let pool = connect().await;
    let _cleanup = cleanup(&pool).await;
    seed_timetable(&pool, STP_DATE).await;
    seed_user(&pool).await;
    let (owner, _publishes) = publisher(&pool).await;
    let date = day(STP_DATE);
    let journey = occurrence(&pool, "auto", "depart_after", "07:45", USUAL, date).await;
    let first = leg_ids(&pool, journey).await[0];
    // There at 08:05: after RG0001 (07:50, the earliest arrival) has left.
    let there = bus("Home", "Regular A", london(date, 7, 55));
    add_leg(&pool, journey, &there, Some(first)).await;
    cancel_the_usual_train(&owner).await;
    let swept = run_sweep(&app(&pool), &config(), evening_before(date))
        .await
        .expect("sweep");
    assert_eq!(swept.committed, 1, "{swept:?}");
    assert_eq!(legs_of(&pool, journey).await, [untracked(), auto("RG0003")]);
}

/// A bus added where the day's two trains change has no place on a direct
/// train: the sweep takes a way that changes there, or none.
#[tokio::test]
#[ignore = "requires a live database: DATABASE_URL"]
async fn a_leg_added_at_a_change_needs_a_train_that_calls_there() {
    let pool = connect().await;
    let date = day(DATE);
    let evening = evening_before(date);
    for (mode, runs) in [
        ("auto", false),
        ("auto", true),
        ("manual", false),
        ("manual", true),
    ] {
        let case = format!("{mode}, {runs}");
        let _cleanup = cleanup(&pool).await;
        seed_timetable(&pool, DATE).await;
        if runs {
            seed_change(&pool, DATE).await;
        }
        seed_user(&pool).await;
        let journey = two_train_occurrence(&pool, mode, date).await;
        let minted = leg_ids(&pool, journey).await;
        let between = bus("Regular X", "Regular X", london(date, 8, 10));
        let between = add_leg(&pool, journey, &between, Some(minted[1])).await;
        let swept = run_sweep(&app(&pool), &config(), evening)
            .await
            .expect("sweep");
        let (status, plan) = plan_of(&pool, journey).await;
        if !runs {
            assert_eq!(swept.no_service, 1, "{case}: {swept:?}");
            assert_eq!(status.as_deref(), Some("no_service"), "{case}");
            let legs = [minted[0], between, minted[1]];
            assert_eq!(leg_ids(&pool, journey).await, legs, "{case}");
            assert_eq!(unmatched_windows(&pool, journey).await.len(), 2, "{case}");
            continue;
        }
        assert_eq!(plan["reason"], "usual", "{case}: {plan}");
        assert_eq!(
            plan["alternatives"],
            serde_json::json!([]),
            "{case}: {plan}"
        );
        assert_eq!(leg_ids(&pool, journey).await[1], between, "{case}");
        if mode == "auto" {
            assert_eq!(
                legs_of(&pool, journey).await,
                [auto("RG7001"), untracked(), auto("RG7002")]
            );
        } else {
            assert_eq!(status.as_deref(), Some("suggested"), "{case}");
        }
    }
}

/// In remind mode a deleted leg is out of what is suggested, timed and
/// saved, whether it goes before the sweep plans the day or after.
#[tokio::test]
#[ignore = "requires a live database: DATABASE_URL"]
async fn a_suggestion_leaves_out_the_leg_the_owner_deleted() {
    let pool = connect().await;
    let date = day(DATE);
    let evening = evening_before(date);
    let _now = crate::routes::pin_london_now_for_tests(evening);
    for swept_first in [false, true] {
        let _cleanup = cleanup(&pool).await;
        seed_timetable(&pool, DATE).await;
        seed_change(&pool, DATE).await;
        let token = seed_user(&pool).await;
        let journey = two_train_occurrence(&pool, "manual", date).await;
        exec(
            &pool,
            &format!("UPDATE journeys SET station_buffer_minutes = 10 WHERE id = {journey}"),
        )
        .await;
        let sweep =
            async |now: DateTime<Utc>| run_sweep(&app(&pool), &config(), now).await.expect("sweep");
        let router = router(pool.clone());
        let uri = format!("/Journeys/{journey}");
        let mut stale = Value::Null;
        if swept_first {
            assert_eq!(sweep(evening).await.suggested, 1);
            let (_, detail) = call(&router, "GET", &uri, &token, None).await;
            stale = detail["regularPlan"]["plannedAt"].clone();
        }
        let first = leg_ids(&pool, journey).await[0];
        delete_leg(&pool, journey, first).await;
        // At once, and when the sweep has planned the day again.
        for again in [false, true] {
            let case = format!("{swept_first}, {again}");
            if again {
                let later = evening + Duration::minutes(5);
                assert_eq!(sweep(later).await.suggested, 1, "{case}");
            } else if !swept_first {
                continue;
            }
            let (_, detail) = call(&router, "GET", &uri, &token, None).await;
            let plan = &detail["regularPlan"];
            assert_eq!(plan["status"], "suggested", "{case}: {plan}");
            assert_eq!(plan["reason"], "usual", "{case}: {plan}");
            let choice = &plan["choice"];
            let legs = choice["legs"].as_array().expect("legs");
            assert_eq!(legs.len(), 1, "{case}: {plan}");
            assert_eq!(legs[0]["trainUid"], "RG7002", "{case}: {plan}");
            assert_eq!(choice["departure"], legs[0]["departure"], "{case}: {plan}");
            assert_eq!(choice["changeCount"], 0, "{case}: {plan}");
            // The direct trains go another way than what is left.
            assert_eq!(plan["alternatives"], serde_json::json!([]), "{case}");
            let leave_by: Option<DateTime<Utc>> = sqlx::query_scalar(&format!(
                "SELECT lb.leave_by_at FROM journeys j \
                 LEFT JOIN LATERAL ({}) lb ON TRUE WHERE j.id = $1",
                ds_store::journeys::leave_by_sql("j")
            ))
            .bind(journey)
            .fetch_one(&pool)
            .await
            .expect("leave by");
            assert_eq!(leave_by, Some(london(date, 8, 10)), "{case}");
        }

        let (_, detail) = call(&router, "GET", &uri, &token, None).await;
        let accept = async |planned_at: &Value| {
            call(
                &router,
                "POST",
                &format!("{uri}/regular-plan/accept"),
                &token,
                Some(serde_json::json!({"index": 0, "plannedAt": planned_at})),
            )
            .await
        };
        // The card read before the leg went showed both trains.
        if swept_first {
            let (status, body) = accept(&stale).await;
            assert_eq!(status, StatusCode::CONFLICT, "{body}");
        }
        let (status, body) = accept(&detail["regularPlan"]["plannedAt"]).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(
            legs_of(&pool, journey).await,
            [(Some("RG7002".to_string()), "manual".to_string())]
        );
    }
}

/// A regular journey whose usual itinerary is two trains, ZPA to ZPX and on
/// to ZPB. Neither runs unless [`seed_change`] adds them.
async fn two_train_occurrence(pool: &PgPool, mode: &str, date: NaiveDate) -> i64 {
    let legs = serde_json::json!([
        {"kind": "train", "trainUid": "RG7001", "atocCode": "XR", "originCrs": "ZPA",
         "destinationCrs": "ZPX", "departs": "08:11"},
        {"kind": "train", "trainUid": "RG7002", "atocCode": "XR", "originCrs": "ZPX",
         "destinationCrs": "ZPB", "departs": "08:30"}
    ]);
    let journey = occurrence_of(pool, mode, "arrive_by", "08:46", legs, date).await;
    assert_eq!(leg_ids(pool, journey).await.len(), 2);
    journey
}

/// What the owner accepts takes the place of the day's train, not of the buses
/// they added before and after it.
#[tokio::test]
#[ignore = "requires a live database: DATABASE_URL"]
async fn accepting_a_suggestion_keeps_the_legs_added_to_the_day() {
    let pool = connect().await;
    let _cleanup = cleanup(&pool).await;
    seed_timetable(&pool, DATE).await;
    let token = seed_user(&pool).await;
    let date = day(DATE);
    let evening = evening_before(date);
    let _now = crate::routes::pin_london_now_for_tests(evening);
    // Also when they had deleted the day's own leg.
    for deleted in [false, true] {
        let journey = occurrence(&pool, "manual", "depart_after", "07:45", USUAL, date).await;
        let first = leg_ids(&pool, journey).await[0];
        let there = bus("Home", "Regular A", london(date, 7, 20));
        let there = add_leg(&pool, journey, &there, Some(first)).await;
        let away = bus("Regular B", "Work", london(date, 8, 50));
        let away = add_leg(&pool, journey, &away, None).await;
        let swept = run_sweep(&app(&pool), &config(), evening)
            .await
            .expect("sweep");
        assert_eq!(swept.suggested, 1, "{swept:?}");

        if deleted {
            journeys::delete_leg(&pool, journey, first, USER)
                .await
                .expect("delete");
        }
        let router = router(pool.clone());
        let uri = format!("/Journeys/{journey}");
        let (_, detail) = call(&router, "GET", &uri, &token, None).await;
        let planned_at = detail["regularPlan"]["plannedAt"].clone();
        let (status, body) = call(
            &router,
            "POST",
            &format!("{uri}/regular-plan/accept"),
            &token,
            Some(serde_json::json!({"index": 0, "plannedAt": planned_at})),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(
            legs_of(&pool, journey).await,
            [
                untracked(),
                (Some("RG0002".to_string()), "manual".to_string()),
                untracked()
            ],
            "{deleted}"
        );
        let ids = leg_ids(&pool, journey).await;
        assert_eq!((ids[0], ids[2]), (there, away), "{deleted}");
    }
}

/// A leg to a station no train calls at was saved with the station's code for
/// a name before DS-1267. Deleted then, it isn't planned again by its name.
#[tokio::test]
#[ignore = "requires a live database: DATABASE_URL"]
async fn a_leg_deleted_with_a_code_for_a_name_stays_deleted() {
    let pool = connect().await;
    let _cleanup = cleanup(&pool).await;
    seed_timetable(&pool, DATE).await;
    seed_user(&pool).await;
    let date = day(DATE);
    let _links = FixtureCleanup::new(
        &pool,
        vec![
            "DELETE FROM fixed_links WHERE to_crs = 'ZPC'".to_string(),
            "DELETE FROM tiploc_crs WHERE tiploc = 'RGTSTC'".to_string(),
            "DELETE FROM stations WHERE crs IN ('ZPC', 'ZPE')".to_string(),
        ],
    )
    .await;
    exec(
        &pool,
        "INSERT INTO tiploc_crs (tiploc, crs, station_name, stanox, source_sequence) \
         VALUES ('RGTSTC', 'ZPC', 'Regular C', 'RGC', 1)",
    )
    .await;
    exec(
        &pool,
        "INSERT INTO stations (crs, name) VALUES ('ZPC', 'Regular C'), ('ZPE', 'Regular E')",
    )
    .await;
    exec(
        &pool,
        "INSERT INTO fixed_links (mode, from_crs, to_crs, minutes, valid_from, valid_to, \
                                  days_mask, source_sequence) \
         VALUES ('TUBE', 'ZPB', 'ZPC', 10, '0000', '2359', '1111111', 1)",
    )
    .await;
    // Last, a station whose own name reads like another's code.
    for (name, destination, legs) in [
        ("Regular C", "ZPC", 1),
        ("Regular C", "Regular C", 1),
        ("Regular C", "ZPD", 2),
        ("ZPE", "ZPE", 1),
    ] {
        exec(
            &pool,
            &format!("UPDATE stations SET name = '{name}' WHERE crs = 'ZPC'"),
        )
        .await;
        let journey = occurrence(&pool, "manual", "depart_after", "07:45", USUAL, date).await;
        exec(
            &pool,
            &format!(
                "UPDATE journey_templates SET destination_crs = 'ZPC' \
                 WHERE id = (SELECT source_template_id FROM journeys WHERE id = {journey})"
            ),
        )
        .await;
        sqlx::query("UPDATE journeys SET regular_plan = $2 WHERE id = $1")
            .bind(journey)
            .bind(serde_json::json!({ "ownerEdits": { "removed": [
                { "kind": "untracked", "origin": "Regular B", "destination": destination }
            ] } }))
            .execute(&pool)
            .await
            .expect("store the deletion");
        let swept = run_sweep(&app(&pool), &config(), evening_before(date))
            .await
            .expect("sweep");
        let (status, plan) = plan_of(&pool, journey).await;
        assert_eq!(
            status.as_deref(),
            Some("suggested"),
            "{destination}: {swept:?} {plan}"
        );
        let planned = plan["choice"]["legs"].as_array().expect("legs");
        assert_eq!(planned.len(), legs, "{destination}: {plan}");
        // As it was deleted, for a build that has no names for them.
        assert_eq!(
            plan["ownerEdits"]["removed"][0]["destination"], destination,
            "{plan}"
        );
    }
}

/// The sweep never brings back a leg the owner deleted: neither the day's only
/// train, nor one of two.
#[tokio::test]
#[ignore = "requires a live database: DATABASE_URL"]
async fn a_leg_deleted_from_a_day_stays_deleted() {
    let pool = connect().await;
    let _cleanup = cleanup(&pool).await;
    seed_timetable(&pool, DATE).await;
    seed_user(&pool).await;
    let date = day(DATE);
    let evening = evening_before(date);
    for mode in ["auto", "manual"] {
        // Before the sweep has planned the day, and after.
        for swept_first in [false, true] {
            let case = format!("{mode}, {swept_first}");
            let journey = occurrence(&pool, mode, "depart_after", "07:45", USUAL, date).await;
            let ride = bus("Home", "Work", london(date, 7, 20));
            let ride = add_leg(&pool, journey, &ride, None).await;
            if swept_first {
                run_sweep(&app(&pool), &config(), evening)
                    .await
                    .expect("sweep");
            }
            let train = leg_ids(&pool, journey).await[0];
            assert_ne!(train, ride, "{case}");
            delete_leg(&pool, journey, train).await;
            for now in [evening + Duration::minutes(5), london(date, 5, 10)] {
                run_sweep(&app(&pool), &config(), now).await.expect("sweep");
            }
            assert_eq!(leg_ids(&pool, journey).await, [ride], "{case}");
        }
    }

    let journey = two_train_occurrence(&pool, "auto", date).await;
    let legs = leg_ids(&pool, journey).await;
    delete_leg(&pool, journey, legs[0]).await;
    let swept = run_sweep(&app(&pool), &config(), evening)
        .await
        .expect("sweep");
    // Every way there is direct: nothing for the leg that is left.
    assert_eq!((swept.committed, swept.no_service), (0, 1), "{swept:?}");
    assert_eq!(leg_ids(&pool, journey).await, [legs[1]]);
    assert_eq!(
        plan_of(&pool, journey).await.0.as_deref(),
        Some("no_service")
    );
}

/// A pause, a pause until a date and time away delete a day nobody changed,
/// and keep one with a leg its owner added, edited or deleted.
#[tokio::test]
#[ignore = "requires a live database: DATABASE_URL"]
async fn a_pause_and_time_away_keep_a_day_its_owner_changed() {
    use crate::data::time_away;
    let pool = connect().await;
    let _cleanup = cleanup(&pool).await;
    seed_timetable(&pool, DATE).await;
    seed_user(&pool).await;
    let date = day(DATE);
    let evening = evening_before(date);
    let ride = bus("Home", "Regular A", london(date, 7, 20));
    for how in ["pause", "pause until", "time away"] {
        for change in ["none", "add", "add and delete", "edit", "delete"] {
            let case = format!("{how}, {change}");
            let journey = two_train_occurrence(&pool, "auto", date).await;
            let first = leg_ids(&pool, journey).await[0];
            match change {
                "none" => {}
                "delete" => {
                    journeys::delete_leg(&pool, journey, first, USER)
                        .await
                        .expect("delete");
                }
                "edit" => {
                    // A leg of the sweep's own, as it saves a walk.
                    exec(
                        &pool,
                        &format!(
                            "UPDATE journey_legs SET kind = 'untracked', match_mode = 'manual', \
                                 origin_crs = NULL, destination_crs = NULL, \
                                 transit_mode = 'walk', planned_departure = '{0}', \
                                 planned_arrival = '{0}' WHERE id = {first}",
                            london(date, 7, 0).to_rfc3339()
                        ),
                    )
                    .await;
                    journeys::update_untracked_leg(&pool, journey, first, USER, &ride)
                        .await
                        .expect("edit");
                }
                _ => {
                    let added = add_leg(&pool, journey, &ride, Some(first)).await;
                    if change == "add and delete" {
                        journeys::delete_leg(&pool, journey, added, USER)
                            .await
                            .expect("delete");
                    }
                }
            }
            let template: i64 =
                sqlx::query_scalar("SELECT source_template_id FROM journeys WHERE id = $1")
                    .bind(journey)
                    .fetch_one(&pool)
                    .await
                    .expect("template");
            let deleted = match how {
                "pause" => {
                    regular_journeys::set_active(&pool, template, USER, false, evening)
                        .await
                        .expect("pause")
                        .expect("template exists")
                        .deleted_journey_ids
                }
                "pause until" => {
                    let until = date.succ_opt();
                    regular_journeys::set_paused_until(&pool, template, USER, until, evening)
                        .await
                        .expect("pause")
                        .expect("template exists")
                        .deleted_journey_ids
                }
                _ => {
                    let input = time_away::PeriodInput {
                        starts_on: date,
                        ends_on: date,
                        label: None,
                    };
                    match time_away::create(&pool, USER, &input, evening).await {
                        Ok(time_away::SaveOutcome::Saved {
                            deleted_journey_ids,
                            ..
                        }) => deleted_journey_ids,
                        other => panic!("{case}: {other:?}"),
                    }
                }
            };
            let expected = if change == "none" {
                vec![journey]
            } else {
                vec![]
            };
            assert_eq!(deleted, expected, "{case}");
            exec(&pool, &format!("DELETE FROM journeys WHERE id = {journey}")).await;
        }
    }
}
