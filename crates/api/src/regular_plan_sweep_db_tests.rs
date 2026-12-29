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
        "DELETE FROM tiploc_crs WHERE tiploc IN ('RGTSTA', 'RGTSTB')".to_string(),
    ];
    for date in [DATE, STP_DATE, UNPUBLISHED_DATE] {
        statements.extend([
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
    let usual_itinerary = serde_json::from_value(serde_json::json!({
        "legs": [{
            "kind": "train", "trainUid": usual_uid, "atocCode": usual_operator,
            "originCrs": "ZPA", "destinationCrs": "ZPB", "departs": usual_departs
        }]
    }))
    .expect("usual itinerary");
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
    crate::data::journey_templates::materialize_template(pool, id, USER, date)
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
    exec(
        &owner,
        &format!(
            "DELETE FROM schedule_calling_points_full WHERE service_date = '{STP_DATE}' \
             AND uid = 'RG0002'"
        ),
    )
    .await;
    exec(
        &owner,
        &format!(
            "DELETE FROM schedule_destination_departures WHERE service_date = '{STP_DATE}' \
             AND train_uid = 'RG0002'"
        ),
    )
    .await;
    exec(
        &owner,
        "INSERT INTO schedule_reference_publishes (delivery, completed_at) \
         SELECT 'TEST-REGULAR-PLAN-1', COALESCE(max(completed_at), now()) + interval '1 second' \
         FROM schedule_reference_publishes",
    )
    .await;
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
        let revisions = crate::data::journey_revisions::list_revisions(&pool, journey)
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
        regular_plan_status: None,
        regular_planned_at: None,
    };

    // As a move does before it commits.
    let moving = async || {
        let mut tx = pool.begin().await.expect("begin");
        sqlx::query("SELECT id FROM journeys WHERE id = $1 FOR UPDATE")
            .bind(journey)
            .execute(&mut *tx)
            .await
            .expect("lock");
        crate::data::journey_revisions::mark_owner_planned(&mut tx, journey)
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
    let query = crate::routes::trips::ReplanQuery::depart_after(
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
