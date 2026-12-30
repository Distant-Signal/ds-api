//! "Track this journey again" and "Move this journey" against a live
//! database (`DATABASE_URL`), on synthetic days. The journey: a bus to ZTA,
//! TA0001 (SW) ZTA 07:50 to ZTB 08:20, TB0001 (SN) ZTB 08:30 to ZTC 08:50,
//! then a walk; planned on `DAY1`, at 06:00 London unless a test says
//! otherwise. The tests with trams add [`seed_trams`]'s network.

use axum::body::Body;
use axum::http::{Request, StatusCode, header};
use chrono::{DateTime, NaiveDate, Utc};
use serde_json::{Value, json};
use sqlx::PgPool;
use tower::ServiceExt;

use crate::auth::hash_session_token;
use crate::test_support::{FixtureCleanup, assert_synthetic_date, wait_for_lock_waiters};

const USER: &str = "TEST-JOURNEY-REPEAT-USER";
const VIEWER: &str = "TEST-JOURNEY-REPEAT-VIEWER";
const OTHER: &str = "TEST-JOURNEY-REPEAT-OTHER";
const GROUP: &str = "TEST-JOURNEY-REPEAT-GROUP";
/// The journey's own day, and the same timetable the next day.
const DAY1: &str = "2099-08-04";
const DAY2: &str = "2099-08-05";
/// Only a direct train, ZTA to ZTC: nothing via ZTB.
const DIRECT_ONLY: &str = "2099-08-06";
/// TA0001 renamed TA9001 and three minutes later.
const RENAMED: &str = "2099-08-07";
/// [`RENAMED`]'s trains and a slow direct one.
const SLOW_DIRECT: &str = "2099-08-08";
/// Two changes by way of ZTB, and the direct train a little before them.
const LONG_WAY: &str = "2099-08-09";
/// No timetable.
const UNPUBLISHED: &str = "2099-08-10";

type Train = (
    &'static str,
    &'static str,
    &'static str,
    &'static str,
    &'static str,
    &'static str,
);

/// `(uid, from tiploc, to tiploc, departs, arrives, operator)`.
const USUAL: [Train; 4] = [
    ("TA0001", "TRPTSA", "TRPTSB", "07:50", "08:20", "SW"),
    ("TA0002", "TRPTSA", "TRPTSB", "08:20", "08:50", "SW"),
    ("TB0001", "TRPTSB", "TRPTSC", "08:30", "08:50", "SN"),
    ("TB0002", "TRPTSB", "TRPTSC", "09:00", "09:20", "SN"),
];
const DIRECT: Train = ("TD0001", "TRPTSA", "TRPTSC", "07:52", "08:40", "GW");
const RENAMED_FIRST: Train = ("TA9001", "TRPTSA", "TRPTSB", "07:53", "08:22", "SW");

fn day(text: &str) -> NaiveDate {
    let date: NaiveDate = text.parse().expect("date");
    assert_synthetic_date(date);
    date
}

fn london(date: NaiveDate, h: u32, m: u32) -> DateTime<Utc> {
    common::zone::london_to_utc_earliest(date.and_hms_opt(h, m, 0).unwrap()).unwrap()
}

async fn exec(pool: &PgPool, sql: &str) {
    sqlx::query(sql).execute(pool).await.expect(sql);
}

async fn cleanup(pool: &PgPool) -> FixtureCleanup {
    let mut statements = vec![format!("DELETE FROM groups WHERE id = '{GROUP}'")];
    for user in [USER, VIEWER, OTHER] {
        statements.extend([
            format!("DELETE FROM unlisted_links WHERE created_by = '{user}'"),
            format!("DELETE FROM journeys WHERE user_id = '{user}'"),
            format!("DELETE FROM journey_templates WHERE user_id = '{user}'"),
            format!("DELETE FROM train_subscriptions WHERE user_id = '{user}'"),
            format!("DELETE FROM sessions WHERE user_id = '{user}'"),
            format!("DELETE FROM users WHERE id = '{user}'"),
        ]);
    }
    statements.push(
        "DELETE FROM tiploc_crs WHERE tiploc IN ('TRPTSA', 'TRPTSB', 'TRPTSC', 'ZZTEST')"
            .to_string(),
    );
    statements.extend([
        "DELETE FROM stations WHERE crs IN ('ZZT', 'ZTB', 'ZTC')".to_string(),
        format!("DELETE FROM transit_feed_versions WHERE network = '{NETWORK}'"),
        format!("DELETE FROM transit_networks WHERE network = '{NETWORK}'"),
        format!("DELETE FROM transit_rail_links WHERE network = '{NETWORK}'"),
        format!("DELETE FROM ingest_freshness WHERE source = 'transit-{NETWORK}-timetable'"),
    ]);
    for date in [
        DAY1,
        DAY2,
        DIRECT_ONLY,
        RENAMED,
        SLOW_DIRECT,
        LONG_WAY,
        UNPUBLISHED,
    ] {
        statements.extend([
            format!("DELETE FROM trains WHERE service_date = '{date}'"),
            format!("DELETE FROM schedule_calling_points_full WHERE service_date = '{date}'"),
            format!("DELETE FROM schedule_destination_departures WHERE service_date = '{date}'"),
            format!("DELETE FROM schedule_services WHERE service_date = '{date}'"),
        ]);
    }
    FixtureCleanup::new(pool, statements).await
}

fn crs_of(tiploc: &str) -> &'static str {
    match tiploc {
        "TRPTSA" => "ZTA",
        "TRPTSB" => "ZTB",
        "ZZTEST" => "ZZT",
        _ => "ZTC",
    }
}

async fn seed_trains(pool: &PgPool, date: &str, trains: &[Train]) {
    exec(
        pool,
        "INSERT INTO tiploc_crs (tiploc, crs, station_name, stanox, source_sequence) VALUES \
         ('TRPTSA', 'ZTA', 'Repeat A', 'RPA', 1), ('TRPTSB', 'ZTB', 'Repeat B', 'RPB', 1), \
         ('TRPTSC', 'ZTC', 'Repeat C', 'RPC', 1), ('ZZTEST', 'ZZT', 'Tram A', 'RPT', 1) \
         ON CONFLICT DO NOTHING",
    )
    .await;
    for (uid, from, to, dep, arr, operator) in trains {
        let (origin, destination) = (crs_of(from), crs_of(to));
        exec(
            pool,
            &format!(
                "INSERT INTO schedule_calling_points_full \
                     (service_date, uid, seq, tiploc, kind, booked_departure, public_departure, \
                      booked_arrival, public_arrival, day_offset, can_board, can_alight) VALUES \
                 ('{date}', '{uid}', 1, '{from}', 'origin', '{dep}', '{dep}', NULL, NULL, 0, TRUE, TRUE), \
                 ('{date}', '{uid}', 2, '{to}', 'terminate', NULL, NULL, '{arr}', '{arr}', 0, TRUE, TRUE)"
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
                 VALUES ('{date}', '{destination}', '{dep}', '{uid}', '{origin}', '{arr}', \
                         '{operator}', '{dep}', '{arr}')"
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

async fn seed_timetables(pool: &PgPool) {
    let mut both = USUAL.to_vec();
    both.push(DIRECT);
    seed_trains(pool, DAY1, &both).await;
    seed_trains(pool, DAY2, &both).await;
    seed_trains(pool, DIRECT_ONLY, &[DIRECT]).await;
    let renamed: Vec<Train> = std::iter::once(RENAMED_FIRST)
        .chain(USUAL[1..].iter().copied())
        .collect();
    seed_trains(pool, RENAMED, &renamed).await;
    seed_trains(pool, SLOW_DIRECT, &renamed).await;
    let slow = ("TD0002", "TRPTSA", "TRPTSC", "07:55", "09:10", "SE");
    seed_trains(pool, SLOW_DIRECT, &[slow]).await;
    let long_way = [
        DIRECT,
        ("TV0001", "TRPTSA", "ZZTEST", "07:56", "08:05", "SW"),
        ("TV0002", "ZZTEST", "TRPTSB", "08:20", "08:30", "SW"),
        ("TV0003", "TRPTSB", "TRPTSC", "08:45", "09:05", "SN"),
    ];
    seed_trains(pool, LONG_WAY, &long_way).await;
}

async fn seed_user(pool: &PgPool, user: &str) -> String {
    exec(
        pool,
        &format!("INSERT INTO users (id, name) VALUES ('{user}', '{user}') ON CONFLICT DO NOTHING"),
    )
    .await;
    let raw = format!("test-raw-session-token-for-{user}");
    sqlx::query(
        "INSERT INTO sessions (id, user_id, refresh_token, created_at, expires_at) \
         VALUES ($1, $2, NULL, NOW(), NOW() + make_interval(days => 14)) \
         ON CONFLICT (id) DO UPDATE SET user_id = EXCLUDED.user_id, \
             expires_at = EXCLUDED.expires_at",
    )
    .bind(hash_session_token(&raw))
    .bind(user)
    .execute(pool)
    .await
    .expect("seed session");
    raw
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
    call_with_key(router, method, uri, token, None, body).await
}

async fn call_with_key(
    router: &axum::Router,
    method: &str,
    uri: &str,
    token: &str,
    key: Option<&str>,
    body: Option<Value>,
) -> (StatusCode, Value) {
    let mut builder = Request::builder()
        .method(method)
        .uri(uri)
        .header(header::COOKIE, format!("distant_signal_session={token}"));
    if let Some(key) = key {
        builder = builder.header("idempotency-key", key);
    }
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

/// The journey (see the module doc), saved through `POST
/// /Journeys/itinerary` on `DAY1`.
async fn save_journey(router: &axum::Router, token: &str) -> i64 {
    let date = day(DAY1);
    let (status, body) = call(
        router,
        "POST",
        "/Journeys/itinerary",
        token,
        Some(json!({"legs": [
            {"kind": "untracked", "transitMode": "bus", "originName": "Home",
             "destinationName": "Repeat A", "plannedDeparture": london(date, 7, 30),
             "plannedArrival": london(date, 7, 45)},
            {"trainUid": "TA0001", "serviceDate": DAY1, "originCrs": "ZTA", "destinationCrs": "ZTB"},
            {"trainUid": "TB0001", "serviceDate": DAY1, "originCrs": "ZTB", "destinationCrs": "ZTC"},
            {"kind": "untracked", "transitMode": "walk", "originName": "Repeat C",
             "destinationName": "Office", "plannedDeparture": london(date, 8, 55),
             "plannedArrival": london(date, 9, 5)},
        ]})),
    )
    .await;
    assert!(status.is_success(), "{status} {body}");
    body["journeyId"].as_i64().expect("journey id")
}

/// An option's train UIDs.
fn uids(option: &Value) -> Vec<String> {
    option["legs"]
        .as_array()
        .expect("legs")
        .iter()
        .filter(|leg| leg["kind"] == "train")
        .map(|leg| leg["trainUid"].as_str().unwrap().to_string())
        .collect()
}

/// An option's legs as `POST /Journeys/itinerary` (and `/move`) take them.
fn request_legs(option: &Value) -> Value {
    option["legs"]
        .as_array()
        .expect("legs")
        .iter()
        .map(|leg| {
            if leg["kind"] == "train" {
                json!({"trainUid": leg["trainUid"], "serviceDate": leg["serviceDate"],
                       "originCrs": leg["originCrs"], "destinationCrs": leg["destinationCrs"]})
            } else {
                json!({"kind": "untracked", "transitMode": leg["transitMode"],
                       "originName": leg["originName"], "destinationName": leg["destinationName"],
                       "plannedDeparture": leg["plannedDeparture"],
                       "plannedArrival": leg["plannedArrival"], "lineName": leg["lineName"],
                       "originStopId": leg["originStopId"],
                       "destinationStopId": leg["destinationStopId"],
                       "transitNetwork": leg["transitNetwork"],
                       "transitLineId": leg["transitLineId"], "headsign": leg["headsign"]})
            }
        })
        .collect()
}

/// Shares `USER`'s journey with `VIEWER`, in `GROUP`.
async fn share(pool: &PgPool, journey: i64) {
    exec(
        pool,
        &format!(
            "INSERT INTO groups (id, name, created_by) VALUES ('{GROUP}', 'Repeat', '{USER}')"
        ),
    )
    .await;
    exec(
        pool,
        &format!(
            "INSERT INTO group_members (group_id, user_id, role) VALUES \
             ('{GROUP}', '{USER}', 'owner'), ('{GROUP}', '{VIEWER}', 'member')"
        ),
    )
    .await;
    exec(
        pool,
        &format!(
            "INSERT INTO group_journeys (group_id, journey_id, added_by) \
             VALUES ('{GROUP}', {journey}, '{USER}')"
        ),
    )
    .await;
}

async fn setup(pool: &PgPool) -> (FixtureCleanup, String) {
    let cleanup = cleanup(pool).await;
    seed_timetables(pool).await;
    let token = seed_user(pool, USER).await;
    (cleanup, token)
}

#[tokio::test]
#[ignore = "requires a live database: DATABASE_URL"]
async fn a_two_leg_journey_repeats_with_the_same_trains_and_its_walks_moved() {
    let pool = connect().await;
    let (_cleanup, token) = setup(&pool).await;
    let _now = crate::routes::pin_london_now_for_tests(london(day(DAY1), 6, 0));
    let router = router(pool.clone());
    let journey = save_journey(&router, &token).await;

    // No date: today, since 07:50 is still ahead.
    let (status, body) = call(
        &router,
        "GET",
        &format!("/Journeys/{journey}/repeat"),
        &token,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(
        (body["date"].as_str(), body["time"].as_str()),
        (Some(DAY1), Some("07:50")),
        "{body}"
    );

    let (status, body) = call(
        &router,
        "GET",
        &format!("/Journeys/{journey}/repeat?date={DAY2}"),
        &token,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["status"], "planned", "{body}");
    assert_eq!(body["reason"], "usual", "{body}");
    // Via the change, so not the faster direct train.
    assert_eq!(body["via"], json!(["ZTB"]), "{body}");
    let choice = &body["choice"];
    assert_eq!(uids(choice), ["TA0001", "TB0001"], "{body}");
    let legs = choice["legs"].as_array().unwrap();
    assert_eq!(legs.len(), 4, "{body}");
    let next = day(DAY2);
    assert_eq!(legs[0]["transitMode"], "bus");
    assert_eq!(
        legs[0]["plannedDeparture"],
        json!(london(next, 7, 30)),
        "{body}"
    );
    assert_eq!(
        legs[3]["plannedArrival"],
        json!(london(next, 9, 5)),
        "{body}"
    );
    assert_eq!(legs[1]["serviceDate"], DAY2);
    // Never an earlier train among the alternatives.
    for alternative in body["alternatives"].as_array().unwrap() {
        assert_eq!(uids(alternative), ["TA0002", "TB0002"], "{body}");
    }

    // Saved as a new journey through the itinerary route.
    let (status, saved) = call(
        &router,
        "POST",
        "/Journeys/itinerary",
        &token,
        Some(json!({"legs": request_legs(choice)})),
    )
    .await;
    assert!(status.is_success(), "{status} {saved}");
    assert_ne!(saved["journeyId"].as_i64(), Some(journey));

    // A later time: the same operator near it.
    let (_, body) = call(
        &router,
        "GET",
        &format!("/Journeys/{journey}/repeat?date={DAY2}&time=08:20"),
        &token,
        None,
    )
    .await;
    assert_eq!(body["reason"], "same_operator", "{body}");
    assert_eq!(uids(&body["choice"]), ["TA0002", "TB0002"], "{body}");
}

/// A walk between two platforms of a station, saved with one name at both
/// ends, says which is which once repeated, and once moved.
#[tokio::test]
#[ignore = "requires a live database: DATABASE_URL"]
async fn an_old_platform_walk_is_repeated_and_moved_with_its_codes() {
    use crate::data::crs_groups;
    struct GroupsGuard(std::sync::Arc<ds_store::station_groups::StationGroups>);
    impl Drop for GroupsGuard {
        fn drop(&mut self) {
            crs_groups::replace(self.0.as_ref().clone());
        }
    }
    let pool = connect().await;
    let (_cleanup, token) = setup(&pool).await;
    exec(
        &pool,
        "INSERT INTO stations (crs, name) VALUES ('ZTC', 'Repeat C')",
    )
    .await;
    let _groups = GroupsGuard(crs_groups::current());
    crs_groups::replace(
        ds_store::station_groups::StationGroups::from_rows([
            ("ZTC", "ZTC", "public"),
            ("ZTC", "ZTD", "member"),
        ])
        .unwrap(),
    );
    let _now = crate::routes::pin_london_now_for_tests(london(day(DAY1), 6, 0));
    let router = router(pool.clone());
    let date = day(DAY1);
    let journey = save(
        &router,
        &token,
        json!([
            {"trainUid": "TB0001", "serviceDate": DAY1, "originCrs": "ZTB", "destinationCrs": "ZTC"},
            {"kind": "untracked", "transitMode": "walk", "originName": "Repeat C",
             "destinationName": "Repeat C", "plannedDeparture": london(date, 8, 50),
             "plannedArrival": london(date, 8, 55)},
        ]),
    )
    .await;
    let mut choice = Value::Null;
    for basis in ["booked", "current"] {
        let (status, body) = call(
            &router,
            "GET",
            &format!("/Journeys/{journey}/repeat?date={DAY2}&basis={basis}"),
            &token,
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        choice = body["choice"].clone();
        let walk = &choice["legs"][1];
        assert_eq!(walk["originName"], "Repeat C (ZTC)", "{body}");
        assert_eq!(walk["destinationName"], "Repeat C (ZTD)", "{body}");
    }
    let (status, moved) = call(
        &router,
        "POST",
        &format!("/Journeys/{journey}/move"),
        &token,
        Some(json!({"legs": request_legs(&choice)})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{moved}");
    let places: (String, String) = sqlx::query_as(
        "SELECT origin_place, destination_place FROM journey_legs \
         WHERE journey_id = $1 AND kind = 'untracked'",
    )
    .bind(journey)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(
        places,
        ("Repeat C (ZTC)".to_string(), "Repeat C (ZTD)".to_string())
    );
}

#[tokio::test]
#[ignore = "requires a live database: DATABASE_URL"]
async fn the_booked_plan_is_repeated_not_the_current_legs() {
    let pool = connect().await;
    let (_cleanup, token) = setup(&pool).await;
    let _now = crate::routes::pin_london_now_for_tests(london(day(DAY1), 6, 0));
    let router = router(pool.clone());
    let journey = save_journey(&router, &token).await;
    // Revision 1 booked the later pair; the legs say the earlier one.
    let date = day(DAY1);
    for (position, uid, dep, arr) in [
        (2, "TA0002", london(date, 8, 20), london(date, 8, 50)),
        (3, "TB0002", london(date, 9, 0), london(date, 9, 20)),
    ] {
        sqlx::query(
            "UPDATE journey_revision_legs SET train_uid = $3, booked_departure = $4, \
                    booked_arrival = $5 \
             WHERE position = $2 AND revision_id = (SELECT id FROM journey_revisions \
                                                    WHERE journey_id = $1 AND revision_no = 1)",
        )
        .bind(journey)
        .bind(position)
        .bind(uid)
        .bind(dep)
        .bind(arr)
        .execute(&pool)
        .await
        .expect("edit revision 1");
    }
    let (_, body) = call(
        &router,
        "GET",
        &format!("/Journeys/{journey}/repeat?date={DAY2}"),
        &token,
        None,
    )
    .await;
    assert_eq!(
        (body["reason"].as_str(), body["time"].as_str()),
        (Some("usual"), Some("08:20")),
        "{body}"
    );
    assert_eq!(uids(&body["choice"]), ["TA0002", "TB0002"], "{body}");

    // An Irish train in the booked plan: not planned again.
    sqlx::query(
        "UPDATE journey_revision_legs SET train_uid = 'ie:A120' \
         WHERE position = 2 AND revision_id = (SELECT id FROM journey_revisions \
                                               WHERE journey_id = $1 AND revision_no = 1)",
    )
    .bind(journey)
    .execute(&pool)
    .await
    .expect("edit revision 1");
    let (status, body) = call(
        &router,
        "GET",
        &format!("/Journeys/{journey}/repeat?date={DAY2}"),
        &token,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(
        (body["status"].as_str(), body["unsupported"].as_str()),
        (Some("unsupported"), Some("irish")),
        "{body}"
    );
}

#[tokio::test]
#[ignore = "requires a live database: DATABASE_URL"]
async fn a_train_that_no_longer_runs_falls_back_and_an_unpublished_day_is_pending() {
    let pool = connect().await;
    let (_cleanup, token) = setup(&pool).await;
    let _now = crate::routes::pin_london_now_for_tests(london(day(DAY1), 6, 0));
    let router = router(pool.clone());
    let journey = save_journey(&router, &token).await;
    let get = |date: &str| {
        let router = router.clone();
        let token = token.clone();
        let uri = format!("/Journeys/{journey}/repeat?date={date}");
        async move { call(&router, "GET", &uri, &token, None).await.1 }
    };

    // TA0001 has a new UID and leaves 3 minutes later: same operator.
    let body = get(RENAMED).await;
    assert_eq!(body["reason"], "same_operator", "{body}");
    assert_eq!(uids(&body["choice"]), ["TA9001", "TB0001"], "{body}");

    // Nothing runs via ZTB: planned without the via, the direct train.
    let body = get(DIRECT_ONLY).await;
    assert_eq!(
        (body["status"].as_str(), body["reason"].as_str()),
        (Some("planned"), Some("best")),
        "{body}"
    );
    assert_eq!(body["via"], json!([]), "{body}");
    assert_eq!(uids(&body["choice"]), ["TD0001"], "{body}");

    let body = get(UNPUBLISHED).await;
    assert_eq!(body["status"], "pending", "{body}");
    assert!(body["choice"].is_null(), "{body}");

    // A day gone by is refused.
    let (status, _) = call(
        &router,
        "GET",
        &format!("/Journeys/{journey}/repeat?date=2099-08-03"),
        &token,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
}

#[tokio::test]
#[ignore = "requires a live database: DATABASE_URL"]
async fn group_viewers_may_repeat_but_others_and_movers_get_404() {
    let pool = connect().await;
    let (_cleanup, token) = setup(&pool).await;
    let viewer = seed_user(&pool, VIEWER).await;
    let other = seed_user(&pool, OTHER).await;
    let _now = crate::routes::pin_london_now_for_tests(london(day(DAY1), 6, 0));
    let router = router(pool.clone());
    let journey = save_journey(&router, &token).await;
    share(&pool, journey).await;
    let uri = format!("/Journeys/{journey}/repeat?date={DAY2}");
    let (status, body) = call(&router, "GET", &uri, &viewer, None).await;
    assert_eq!(
        (status, body["status"].as_str()),
        (StatusCode::OK, Some("planned")),
        "{body}"
    );
    let (status, _) = call(&router, "GET", &uri, &other, None).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let (status, _) = call(
        &router,
        "GET",
        &format!("{uri}&basis=current"),
        &viewer,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let (status, _) = call(
        &router,
        "POST",
        &format!("/Journeys/{journey}/move"),
        &viewer,
        Some(json!({"legs": request_legs(&body["choice"])})),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

/// The repeat plans in a user's slot: the plan sweeps' slots held don't
/// stop it, every user's slot held does.
#[tokio::test]
#[ignore = "requires a live database: DATABASE_URL"]
async fn the_repeat_uses_a_users_slot_not_the_sweeps() {
    let pool = connect().await;
    let (_cleanup, token) = setup(&pool).await;
    let _now = crate::routes::pin_london_now_for_tests(london(day(DAY1), 6, 0));
    let router = router(pool.clone());
    let journey = save_journey(&router, &token).await;
    let uri = format!("/Journeys/{journey}/repeat?date={DAY2}");
    {
        let _regular = crate::routes::trips::hold_regular_sweep_slot().await;
        let _break = crate::routes::trips::hold_break_sweep_slot().await;
        let (status, body) = tokio::time::timeout(
            std::time::Duration::from_secs(60),
            call(&router, "GET", &uri, &token, None),
        )
        .await
        .expect("not waiting on a sweep's slot");
        assert_eq!(
            (status, body["status"].as_str()),
            (StatusCode::OK, Some("planned")),
            "{body}"
        );
    }
    let _users = crate::routes::trips::hold_request_slots().await;
    let (status, _) = call(&router, "GET", &uri, &token, None).await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
}

/// On the delegated listener the busy 503 is the delegated JSON error, as
/// every other delegated error is (DS-392).
#[tokio::test]
#[ignore = "requires a live database: DATABASE_URL"]
async fn a_delegated_repeat_answers_the_busy_503_as_json() {
    use crate::routes::delegated_db_tests::{Auth, grant, harness, send, token};
    let pool = connect().await;
    let (_cleanup, cookie) = setup(&pool).await;
    let _now = crate::routes::pin_london_now_for_tests(london(day(DAY1), 6, 0));
    let journey = save_journey(&router(pool.clone()), &cookie).await;
    let h = harness(pool.clone()).await;
    grant(&h, &cookie, &["journeys:read"]).await;
    let bearer = token(&h, USER, "journeys:read", 0);
    let uri = format!("/Journeys/{journey}/repeat?date={DAY2}");
    let reply = send(&h, "GET", &uri, &Auth::Bearer(&bearer), None, &[]).await;
    assert_eq!(reply.status, StatusCode::OK, "{}", reply.text);
    assert_eq!(reply.json()["status"], "planned", "{}", reply.text);

    let users = crate::routes::trips::hold_request_slots().await;
    let reply = send(&h, "GET", &uri, &Auth::Bearer(&bearer), None, &[]).await;
    assert_eq!(
        reply.status,
        StatusCode::SERVICE_UNAVAILABLE,
        "{}",
        reply.text
    );
    assert_eq!(reply.headers[header::CONTENT_TYPE], "application/json");
    assert_eq!(
        reply.json()["error"],
        "service_unavailable",
        "{}",
        reply.text
    );
    assert!(
        reply.json()["message"]
            .as_str()
            .is_some_and(|message| message.contains("trip plans")),
        "{}",
        reply.text
    );
    // A bad query is the delegated JSON too, not the extractor's text.
    drop(users);
    let reply = send(
        &h,
        "GET",
        &format!("/Journeys/{journey}/repeat?date=soon"),
        &Auth::Bearer(&bearer),
        None,
        &[],
    )
    .await;
    assert_eq!(reply.status, StatusCode::BAD_REQUEST, "{}", reply.text);
    assert_eq!(reply.json()["error"], "bad_request", "{}", reply.text);
}

/// `(revision count, revision 1's train UIDs and dates)`.
async fn revisions_of(pool: &PgPool, journey: i64) -> (i64, Vec<(Option<String>, NaiveDate)>) {
    let count: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM journey_revisions WHERE journey_id = $1")
            .bind(journey)
            .fetch_one(pool)
            .await
            .unwrap();
    let booked = sqlx::query_as(
        "SELECT l.train_uid, l.service_date FROM journey_revision_legs l \
         JOIN journey_revisions r ON r.id = l.revision_id \
         WHERE r.journey_id = $1 AND r.revision_no = 1 ORDER BY l.position",
    )
    .bind(journey)
    .fetch_all(pool)
    .await
    .unwrap();
    (count, booked)
}

/// A journey an older release made has no revision: a move writes revision 1
/// from the moved legs, with nothing to undo.
#[tokio::test]
#[ignore = "requires a live database: DATABASE_URL"]
async fn a_journey_with_no_revision_can_be_moved() {
    let pool = connect().await;
    let (_cleanup, token) = setup(&pool).await;
    let _now = crate::routes::pin_london_now_for_tests(london(day(DAY1), 6, 0));
    let router = router(pool.clone());
    let journey = save_journey(&router, &token).await;
    let (status, preview) = call(
        &router,
        "GET",
        &format!("/Journeys/{journey}/repeat?basis=current&date={DAY2}&time=08:20"),
        &token,
        None,
    )
    .await;
    assert_eq!(
        (status, preview["status"].as_str()),
        (StatusCode::OK, Some("planned")),
        "{preview}"
    );
    // Only now: the preview is planned from the revision.
    sqlx::query("DELETE FROM journey_revisions WHERE journey_id = $1")
        .bind(journey)
        .execute(&pool)
        .await
        .unwrap();
    let (status, body) = call(
        &router,
        "POST",
        &format!("/Journeys/{journey}/move"),
        &token,
        Some(json!({"legs": request_legs(&preview["choice"])})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["revisionNo"], 1, "{body}");
    assert!(body["undoRevisionNo"].is_null(), "{body}");
    let (revisions, booked) = revisions_of(&pool, journey).await;
    assert_eq!(revisions, 1);
    let dates: Vec<NaiveDate> = booked.into_iter().map(|(_, date)| date).collect();
    assert_eq!(dates, [day(DAY2); 4]);
}

#[tokio::test]
#[ignore = "requires a live database: DATABASE_URL"]
#[expect(clippy::too_many_lines, reason = "one scenario: move, then move again")]
async fn a_move_replans_every_leg_and_keeps_the_journey() {
    let pool = connect().await;
    let (_cleanup, token) = setup(&pool).await;
    let _now = crate::routes::pin_london_now_for_tests(london(day(DAY1), 6, 0));
    let router = router(pool.clone());
    let journey = save_journey(&router, &token).await;
    // Made from a regular journey, whose sweep had suggested a train.
    let template: i64 = sqlx::query_scalar(
        "INSERT INTO journey_templates (user_id, custom_name) VALUES ($1, 'Commute') RETURNING id",
    )
    .bind(USER)
    .fetch_one(&pool)
    .await
    .expect("template");
    sqlx::query(
        "UPDATE journeys SET source_template_id = $2, regular_plan = '{}', \
                regular_plan_status = 'suggested', regular_planned_at = now() WHERE id = $1",
    )
    .bind(journey)
    .bind(template)
    .execute(&pool)
    .await
    .unwrap();

    let (status, preview) = call(
        &router,
        "GET",
        &format!("/Journeys/{journey}/repeat?basis=current&date={DAY2}&time=08:20"),
        &token,
        None,
    )
    .await;
    assert_eq!(
        (status, preview["status"].as_str()),
        (StatusCode::OK, Some("planned")),
        "{preview}"
    );
    let (status, body) = call(
        &router,
        "POST",
        &format!("/Journeys/{journey}/move"),
        &token,
        Some(json!({"legs": request_legs(&preview["choice"])})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["revisionNo"], 1, "{body}");
    // Still being planned: the booked plan is the moved one.
    let next = day(DAY2);
    assert_eq!(
        revisions_of(&pool, journey).await,
        (
            1,
            vec![
                (None, next),
                (Some("TA0002".to_string()), next),
                (Some("TB0002".to_string()), next),
                (None, next),
            ]
        )
    );
    let (kept, status): (Option<i64>, Option<String>) = sqlx::query_as(
        "SELECT source_template_id, regular_plan_status FROM journeys WHERE id = $1",
    )
    .bind(journey)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!((kept, status), (Some(template), None));

    // With a later revision, a move is the next one; the others stay.
    {
        let mut tx = pool.begin().await.unwrap();
        crate::data::journey_revisions::append_revision(
            &mut tx,
            journey,
            &crate::data::journey_revisions::RevisionMeta::user_choice(),
            None,
            Utc::now(),
        )
        .await
        .expect("revision 2");
        tx.commit().await.unwrap();
    }
    let (_, preview) = call(
        &router,
        "GET",
        &format!("/Journeys/{journey}/repeat?basis=current&date={DAY2}&time=07:50"),
        &token,
        None,
    )
    .await;
    assert_eq!(uids(&preview["choice"]), ["TA0001", "TB0001"], "{preview}");
    let (status, body) = call(
        &router,
        "POST",
        &format!("/Journeys/{journey}/move"),
        &token,
        Some(json!({"legs": request_legs(&preview["choice"])})),
    )
    .await;
    assert_eq!(
        (status, body["revisionNo"].as_i64()),
        (StatusCode::OK, Some(3)),
        "{body}"
    );
    let (count, booked) = revisions_of(&pool, journey).await;
    assert_eq!(count, 3);
    assert_eq!(
        booked[1].0.as_deref(),
        Some("TA0002"),
        "revision 1 is untouched"
    );
}

/// "Track this journey again" repeats what the traveller planned: a plan
/// chosen once a train had live data, but neither one a break made nor one
/// chosen after the start.
#[tokio::test]
#[ignore = "requires a live database: DATABASE_URL"]
async fn tracking_again_repeats_the_last_plan_chosen_before_the_start() {
    let pool = connect().await;
    let date = day(DAY1);
    for (what, cause, changed_at, repeated) in [
        ("their choice", Some("user_choice"), (6, 0), "TA0002"),
        ("our change", None, (6, 0), "TA0002"),
        ("a missed train", Some("user_missed"), (6, 0), "TA0001"),
        ("after the bus left", Some("user_choice"), (7, 40), "TA0001"),
    ] {
        let (_cleanup, token) = setup(&pool).await;
        let _now = crate::routes::pin_london_now_for_tests(london(date, 6, 0));
        let router = router(pool.clone());
        let journey = save_journey(&router, &token).await;
        let mut tx = pool.begin().await.unwrap();
        crate::data::journey_revisions::append_revision(
            &mut tx,
            journey,
            &crate::data::journey_revisions::RevisionMeta {
                cause: cause.map(str::to_string),
                ..crate::data::journey_revisions::RevisionMeta::user_choice()
            },
            None,
            Utc::now(),
        )
        .await
        .expect("revision 2");
        sqlx::query(
            "UPDATE journey_revisions SET created_at = $2 \
             WHERE journey_id = $1 AND revision_no = 2",
        )
        .bind(journey)
        .bind(london(date, changed_at.0, changed_at.1))
        .execute(&mut *tx)
        .await
        .expect("date revision 2");
        for (position, uid, dep, arr) in [
            (2, "TA0002", london(date, 8, 20), london(date, 8, 50)),
            (3, "TB0002", london(date, 9, 0), london(date, 9, 20)),
        ] {
            sqlx::query(
                "UPDATE journey_revision_legs SET train_uid = $3, booked_departure = $4, \
                        booked_arrival = $5 \
                 WHERE position = $2 AND revision_id = (SELECT id FROM journey_revisions \
                                                        WHERE journey_id = $1 AND revision_no = 2)",
            )
            .bind(journey)
            .bind(position)
            .bind(uid)
            .bind(dep)
            .bind(arr)
            .execute(&mut *tx)
            .await
            .expect("edit revision 2");
        }
        tx.commit().await.unwrap();
        let (status, body) = call(
            &router,
            "GET",
            &format!("/Journeys/{journey}/repeat?date={DAY2}"),
            &token,
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{what}: {body}");
        assert_eq!(uids(&body["choice"])[0], repeated, "{what}: {body}");
    }
}

/// A move whose answer was lost and sent again with its key gets that
/// answer, even once the journey has started, and changes nothing more.
/// Without a key it is written again, after a break as another revision.
#[tokio::test]
#[ignore = "requires a live database: DATABASE_URL"]
async fn a_move_retried_with_its_key_is_one_move() {
    let pool = connect().await;
    let (_cleanup, token) = setup(&pool).await;
    let router = router(pool.clone());
    let now = crate::routes::pin_london_now_for_tests(london(day(DAY1), 6, 0));
    let journey = save_journey(&router, &token).await;
    {
        let mut tx = pool.begin().await.unwrap();
        crate::data::journey_revisions::append_revision(
            &mut tx,
            journey,
            &crate::data::journey_revisions::RevisionMeta::user_choice(),
            None,
            Utc::now(),
        )
        .await
        .expect("revision 2");
        tx.commit().await.unwrap();
    }
    let uri = format!("/Journeys/{journey}/move");
    let body = json!({"legs": [{"trainUid": "TA0002", "serviceDate": DAY2,
                                "originCrs": "ZTA", "destinationCrs": "ZTB"}]});
    let other = json!({"legs": [{"trainUid": "TA0001", "serviceDate": DAY2,
                                 "originCrs": "ZTA", "destinationCrs": "ZTB"}]});
    let send = async |key: Option<&str>, body: &Value| {
        call_with_key(&router, "POST", &uri, &token, key, Some(body.clone())).await
    };
    let (status, first) = send(Some("move"), &body).await;
    assert_eq!(status, StatusCode::OK, "{first}");
    assert_eq!(first["undoRevisionNo"], 2, "{first}");
    assert!(first.get("timetableNotSaved").is_none(), "{first}");
    assert!(first.get("replacedLegs").is_none(), "{first}");
    assert_eq!(
        send(Some("move"), &body).await,
        (StatusCode::OK, first.clone())
    );
    let (status, refused) = send(Some("move"), &other).await;
    assert_eq!(status, StatusCode::CONFLICT, "{refused}");
    assert_eq!(
        refused,
        "This Idempotency-Key was already used for a different request."
    );
    assert_eq!(revisions_of(&pool, journey).await.0, 3);

    let (status, again) = send(None, &body).await;
    assert_eq!(status, StatusCode::OK, "{again}");
    assert_eq!(
        (&again["revisionNo"], &again["undoRevisionNo"]),
        (&json!(4), &json!(3))
    );

    // Someone else's retry is a 404, and so is one for a deleted journey.
    let stranger = seed_user(&pool, OTHER).await;
    let (status, _) = call_with_key(
        &router,
        "POST",
        &uri,
        &stranger,
        Some("move"),
        Some(body.clone()),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    drop(now);
    let _now = crate::routes::pin_london_now_for_tests(london(day(DAY2), 8, 30));
    assert_eq!(send(Some("move"), &body).await, (StatusCode::OK, first));
    let (status, _) = send(Some("late"), &body).await;
    assert_eq!(status, StatusCode::CONFLICT);

    exec(&pool, &format!("DELETE FROM journeys WHERE id = {journey}")).await;
    let (status, _) = send(Some("move"), &body).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

/// A retry that meets the journey's delete half way waits for it, and
/// answers by how it ends.
#[tokio::test]
#[ignore = "requires a live database: DATABASE_URL"]
async fn a_move_retried_during_the_delete_is_a_404_once_it_is_gone() {
    let pool = connect().await;
    let (_cleanup, token) = setup(&pool).await;
    let router = router(pool.clone());
    let _now = crate::routes::pin_london_now_for_tests(london(day(DAY1), 6, 0));
    let journey = save_journey(&router, &token).await;
    let uri = format!("/Journeys/{journey}/move");
    let body = json!({"legs": [{"trainUid": "TA0002", "serviceDate": DAY2,
                                "originCrs": "ZTA", "destinationCrs": "ZTB"}]});
    let send =
        async || call_with_key(&router, "POST", &uri, &token, Some("k"), Some(body.clone())).await;
    let first = send().await;
    assert_eq!(first.0, StatusCode::OK, "{}", first.1);
    for deleted in [false, true] {
        let mut tx = pool.begin().await.unwrap();
        sqlx::query("DELETE FROM journeys WHERE id = $1")
            .bind(journey)
            .execute(&mut *tx)
            .await
            .unwrap();
        let (answer, ()) = tokio::join!(send(), async {
            wait_for_lock_waiters(&pool, 1).await;
            if deleted {
                tx.commit().await.unwrap();
            } else {
                tx.rollback().await.unwrap();
            }
        });
        if deleted {
            assert_eq!(answer.0, StatusCode::NOT_FOUND, "{}", answer.1);
        } else {
            assert_eq!(answer, first);
        }
    }
}

/// A move without a key while the account is being deleted waits for the
/// deletion holding nothing it needs, and is then a 404. The regular plan
/// sweep's choice of trains and a replan are the same write.
#[tokio::test]
#[ignore = "requires a live database: DATABASE_URL"]
async fn a_move_during_account_deletion_holds_nothing_it_needs() {
    let pool = connect().await;
    let (_cleanup, token) = setup(&pool).await;
    let router = router(pool.clone());
    let _now = crate::routes::pin_london_now_for_tests(london(day(DAY1), 6, 0));
    let journey = save_journey(&router, &token).await;
    let uri = format!("/Journeys/{journey}/move");
    let body = json!({"legs": [{"trainUid": "TA0002", "serviceDate": DAY2,
                                "originCrs": "ZTA", "destinationCrs": "ZTB"}]});

    // As `data::account::delete_account` does, step by step.
    let mut tx = pool.begin().await.unwrap();
    sqlx::query("SELECT id FROM users WHERE id = $1 FOR UPDATE")
        .bind(USER)
        .execute(&mut *tx)
        .await
        .unwrap();
    let (answer, free) = tokio::join!(call(&router, "POST", &uri, &token, Some(body)), async {
        wait_for_lock_waiters(&pool, 1).await;
        let free = sqlx::query("SELECT id FROM journeys WHERE id = $1 FOR UPDATE NOWAIT")
            .bind(journey)
            .execute(&mut *tx)
            .await;
        if free.is_err() {
            // So the cleanup has no lock to wait for.
            tx.rollback().await.unwrap();
            return free;
        }
        sqlx::query("DELETE FROM users WHERE id = $1")
            .bind(USER)
            .execute(&mut *tx)
            .await
            .unwrap();
        tx.commit().await.unwrap();
        free
    });
    free.expect("the waiting move doesn't hold the journey");
    assert_eq!(answer.0, StatusCode::NOT_FOUND, "{}", answer.1);
}

/// Of two different moves at once, the second would replace a plan it never
/// saw: it is told so, not that the journey is gone.
#[tokio::test]
#[ignore = "requires a live database: DATABASE_URL"]
async fn the_second_of_two_moves_at_once_is_told_the_plan_changed() {
    let pool = connect().await;
    let (_cleanup, token) = setup(&pool).await;
    let router = router(pool.clone());
    let _now = crate::routes::pin_london_now_for_tests(london(day(DAY1), 6, 0));
    let journey = save_journey(&router, &token).await;
    let uri = format!("/Journeys/{journey}/move");
    let send = async |key: Option<&str>, uid: &str| {
        let body = json!({"legs": [{"trainUid": uid, "serviceDate": DAY2,
                                    "originCrs": "ZTA", "destinationCrs": "ZTB"}]});
        call_with_key(&router, "POST", &uri, &token, key, Some(body)).await
    };
    for keys in [[Some("one"), Some("two")], [None, None]] {
        // Both read the journey before either may change it.
        let mut tx = pool.begin().await.unwrap();
        sqlx::query("SELECT id FROM journeys WHERE id = $1 FOR UPDATE")
            .bind(journey)
            .execute(&mut *tx)
            .await
            .unwrap();
        let (one, two, ()) =
            tokio::join!(send(keys[0], "TA0001"), send(keys[1], "TA0002"), async {
                wait_for_lock_waiters(&pool, 2).await;
                tx.rollback().await.unwrap();
            });
        let (moved, refused) = if one.0 == StatusCode::OK {
            (one, two)
        } else {
            (two, one)
        };
        assert_eq!(moved.0, StatusCode::OK, "{}", moved.1);
        assert_eq!(
            refused,
            (
                StatusCode::CONFLICT,
                json!("This journey's plan changed; reload the journey.")
            )
        );
        let legs: Vec<i64> =
            sqlx::query_scalar("SELECT id FROM journey_legs WHERE journey_id = $1")
                .bind(journey)
                .fetch_all(&pool)
                .await
                .unwrap();
        assert_eq!(json!(legs), moved.1["newLegIds"]);
    }
}

/// As `POST /Journeys/itinerary`: the ride is kept and its timetable link
/// is not, and the answer says which leg and why.
#[tokio::test]
#[ignore = "requires a live database: DATABASE_URL"]
async fn a_move_keeps_a_ride_that_is_not_in_the_timetable() {
    let pool = connect().await;
    let (_cleanup, token) = setup(&pool).await;
    seed_trams(&pool, true).await;
    let _switch = crate::data::transit_planning::set_switch_for_tests(&[NETWORK]);
    let _now = crate::routes::pin_london_now_for_tests(london(day(DAY1), 6, 0));
    let router = router(pool.clone());
    let journey = save_tram_between(&router, &token).await;
    let uri = format!("/Journeys/{journey}/move");
    let date = day(DAY2);
    let legs = |field: &str, value: Value| {
        let mut ride = tram(STOP_A, STOP_B, london(date, 7, 0), london(date, 7, 30));
        ride["originName"] = json!("Tram A");
        ride["destinationName"] = json!("Tram B");
        ride[field] = value;
        json!({"legs": [
            {"trainUid": "TT0003", "serviceDate": DAY2, "originCrs": "ZTA", "destinationCrs": "ZZT"},
            ride,
            {"trainUid": "TB0001", "serviceDate": DAY2, "originCrs": "ZTB", "destinationCrs": "ZTC"},
        ]})
    };
    for (field, value, reason, stop) in [
        ("transitLineId", "purple", "line_unknown", Some(STOP_B)),
        (
            "transitNetwork",
            "nowhere",
            "network_unavailable",
            Some(STOP_B),
        ),
        ("destinationStopId", "9400ZZTTZZZ", "stop_unknown", None),
    ] {
        let body = legs(field, json!(value));
        let (status, moved) = call_with_key(
            &router,
            "POST",
            &uri,
            &token,
            Some(field),
            Some(body.clone()),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{field}: {moved}");
        assert_eq!(
            moved["timetableNotSaved"],
            json!([{"legPublicId": moved["newLegPublicIds"][1], "reason": reason}]),
            "{moved}"
        );
        // A retry says so too.
        let again = call_with_key(&router, "POST", &uri, &token, Some(field), Some(body)).await;
        assert_eq!(again, (StatusCode::OK, moved));
        let (linked, saved_stop, name): (bool, Option<String>, Option<String>) = sqlx::query_as(
            "SELECT transit_network IS NOT NULL OR transit_line_id IS NOT NULL, \
                    destination_stop_id, destination_place \
             FROM journey_legs WHERE journey_id = $1 AND transit_mode = 'tram'",
        )
        .bind(journey)
        .fetch_one(&pool)
        .await
        .unwrap();
        assert!(!linked, "{field}");
        assert_eq!(saved_stop.as_deref(), stop, "{field}");
        assert_eq!(name.as_deref(), Some("Tram B"), "{field}");
    }

    // Malformed is still a 400, and moves nothing.
    let before = revisions_of(&pool, journey).await;
    let malformed = legs("transitLineId", json!(format!("{NETWORK}:blue")));
    let (status, refused) = call(&router, "POST", &uri, &token, Some(malformed)).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{refused}");
    assert_eq!(revisions_of(&pool, journey).await, before);

    let linked = legs("transitLineId", json!("blue"));
    let (status, moved) = call(&router, "POST", &uri, &token, Some(linked)).await;
    assert_eq!(status, StatusCode::OK, "{moved}");
    assert!(moved.get("timetableNotSaved").is_none(), "{moved}");
}

/// A move with a break open: the train that broke keeps its fate, and only a
/// move to another date is what Delay Repay is measured against. On another
/// date the plan that broke no longer says the journey has started.
#[tokio::test]
#[ignore = "requires a live database: DATABASE_URL"]
async fn a_cancelled_journey_can_be_moved_to_another_day() {
    let pool = connect().await;
    let date = day(DAY1);
    for (to, baseline, in_plan) in [(DAY2, 2, true), (DAY1, 1, true), (DAY2, 3, false)] {
        let (_cleanup, token) = setup(&pool).await;
        let _now = crate::routes::pin_london_now_for_tests(london(date, 6, 0));
        let router = router(pool.clone());
        let journey = save_journey(&router, &token).await;
        // Its second train, the third leg.
        sqlx::query(
            "INSERT INTO journey_breaks (journey_id, user_id, cause, fault, severity, \
                 trigger_leg_id, break_position, fingerprint) \
             SELECT journey_id, $2, 'cancelled', 'operator', 3, id, 3, 'f' \
             FROM journey_legs WHERE journey_id = $1 AND leg_order = 3",
        )
        .bind(journey)
        .bind(USER)
        .execute(&pool)
        .await
        .expect("break");
        let before = if in_plan { 1 } else { 2 };
        if !in_plan {
            // A later plan, which doesn't have the leg it is about.
            exec(
                &pool,
                &format!(
                    "WITH later AS (UPDATE journey_revisions SET revision_no = 2 \
                                    WHERE journey_id = {journey} RETURNING id) \
                     UPDATE journey_revision_legs SET source_leg_id = NULL \
                     WHERE position = 3 AND revision_id = (SELECT id FROM later)"
                ),
            )
            .await;
        }
        let (_, preview) = call(
            &router,
            "GET",
            &format!("/Journeys/{journey}/repeat?basis=current&date={to}&time=08:20"),
            &token,
            None,
        )
        .await;
        let legs = json!({"legs": request_legs(&preview["choice"])});
        let uri = format!("/Journeys/{journey}/move");
        let (status, body) = call(&router, "POST", &uri, &token, Some(legs.clone())).await;
        assert_eq!(
            (status, body["revisionNo"].as_i64()),
            (StatusCode::OK, Some(before + 1)),
            "to {to}: {body}"
        );
        let fates: Vec<String> = sqlx::query_scalar(
            "SELECT l.fate FROM journey_revision_legs l \
             JOIN journey_revisions r ON r.id = l.revision_id \
             WHERE r.journey_id = $1 AND r.revision_no = $2 ORDER BY l.position",
        )
        .bind(journey)
        .bind(before)
        .fetch_all(&pool)
        .await
        .unwrap();
        let broken = if in_plan { "cancelled" } else { "not_used" };
        assert_eq!(fates, ["not_used", "not_used", broken, "not_used"]);
        let (measured_against, cause): (i32, Option<String>) = sqlx::query_as(
            "SELECT (SELECT revision_no FROM journey_revisions \
                      WHERE journey_id = $1 AND is_compensation_baseline), \
                    (SELECT cause FROM journey_revisions WHERE journey_id = $1 AND revision_no = $2)",
        )
        .bind(journey)
        .bind(before + 1)
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(
            (measured_against, cause.as_deref()),
            (baseline, Some("cancelled")),
            "to {to}"
        );

        // Past every departure of the first day.
        let _now = crate::routes::pin_london_now_for_tests(london(date, 12, 0));
        let (status, body) = call(&router, "POST", &uri, &token, Some(legs)).await;
        let expected = if to == DAY1 {
            StatusCode::CONFLICT
        } else {
            StatusCode::OK
        };
        assert_eq!(status, expected, "to {to}, again: {body}");
    }
}

#[tokio::test]
#[ignore = "requires a live database: DATABASE_URL"]
async fn a_journey_that_has_started_is_not_moved() {
    let pool = connect().await;
    let (_cleanup, token) = setup(&pool).await;
    let router = router(pool.clone());
    let journey = {
        let _now = crate::routes::pin_london_now_for_tests(london(day(DAY1), 6, 0));
        save_journey(&router, &token).await
    };
    let (_, preview) = {
        let _now = crate::routes::pin_london_now_for_tests(london(day(DAY1), 6, 0));
        call(
            &router,
            "GET",
            &format!("/Journeys/{journey}/repeat?basis=current&date={DAY2}"),
            &token,
            None,
        )
        .await
    };
    // The bus left at 07:30.
    let _now = crate::routes::pin_london_now_for_tests(london(day(DAY1), 7, 35));
    let (status, body) = call(
        &router,
        "POST",
        &format!("/Journeys/{journey}/move"),
        &token,
        Some(json!({"legs": request_legs(&preview["choice"])})),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_eq!(body, "This journey has started, so it can't be moved.");
    assert_eq!(
        revisions_of(&pool, journey).await.1[1].0.as_deref(),
        Some("TA0001")
    );
}

async fn connect() -> PgPool {
    ds_store::test_support::connect().await
}

// --- With trams ------------------------------------------------------------

const NETWORK: &str = "test-repeat";
/// The tram stops: `STOP_A` is at the station ZZT, and `STOP_B`, 30 minutes
/// away, at ZTB only when a test links them.
const STOP_A: &str = ds_store::test_support::transit::A;
const STOP_B: &str = ds_store::test_support::transit::B;
const TRAM_TRAINS: [Train; 4] = [
    ("TT0001", "ZZTEST", "TRPTSC", "08:30", "09:00", "SW"),
    ("TT0002", "ZZTEST", "TRPTSC", "09:00", "09:30", "SW"),
    ("TT0003", "TRPTSA", "ZZTEST", "06:30", "06:50", "SW"),
    ("TT0004", "TRPTSA", "ZZTEST", "07:00", "07:20", "GW"),
];

/// The `ds_store` test feed on `DAY1` and `DAY2` (trams from `STOP_A` at
/// 06:00 and 07:00, a replacement bus at 08:00, a tram back at 07:30), with
/// a tram back every 10 minutes from 07:40 to 08:40, and [`TRAM_TRAINS`].
async fn seed_trams(pool: &PgPool, link_b: bool) {
    use common::transit::{RailLinkKind, TimetableRows, TransitRailLink};
    use ds_store::test_support::transit::{feed, seed_feed};
    let (mut parts, mut manifest) = feed(NETWORK, day(DAY2));
    for (part, _) in &mut parts {
        match &mut part.rows {
            TimetableRows::Trips(trips) => {
                let back = trips
                    .iter()
                    .find(|trip| trip.pattern_id == "in")
                    .expect("a tram back")
                    .clone();
                for minutes in (460..=520).step_by(10) {
                    let mut trip = back.clone();
                    trip.trip_id = format!("T{minutes}");
                    trip.start_s = minutes * 60;
                    trips.push(trip);
                }
                manifest.counts.trips = trips.len().try_into().unwrap();
            }
            TimetableRows::RailLinks(links) if link_b => links.push(TransitRailLink {
                stop_id: STOP_B.to_owned(),
                crs: "ZTB".to_owned(),
                tiploc: "TRPTSB".to_owned(),
                kind: RailLinkKind::Interchange,
                note: None,
            }),
            _ => {}
        }
    }
    seed_feed(pool, &parts, &manifest, day(DAY2)).await;
    exec(
        pool,
        "INSERT INTO stations (crs, name, latitude, longitude) VALUES \
         ('ZZT', 'Tram A', 53.4, -2.2), ('ZTB', 'Repeat B', 53.4, -2.2) ON CONFLICT DO NOTHING",
    )
    .await;
    for date in [DAY1, DAY2] {
        seed_trains(pool, date, &TRAM_TRAINS).await;
    }
}

/// A tram ride as `POST /Journeys/itinerary` takes it.
fn tram(from: &str, to: &str, departs: DateTime<Utc>, arrives: DateTime<Utc>) -> Value {
    json!({"kind": "untracked", "transitMode": "tram", "originStopId": from,
           "destinationStopId": to, "plannedDeparture": departs, "plannedArrival": arrives,
           "transitNetwork": NETWORK, "transitLineId": "blue"})
}

async fn save(router: &axum::Router, token: &str, legs: Value) -> i64 {
    let (status, body) = call(
        router,
        "POST",
        "/Journeys/itinerary",
        token,
        Some(json!({ "legs": legs })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    for leg in body["legs"].as_array().unwrap() {
        assert!(leg.get("timetableNotSaved").is_none(), "{body}");
    }
    body["journeyId"].as_i64().expect("journey id")
}

/// A walk to `STOP_B`, the 07:40 tram, and TT0001 at 08:30 to ZTC, on
/// `DAY1`.
async fn save_tram_first(router: &axum::Router, token: &str) -> i64 {
    let date = day(DAY1);
    save(
        router,
        token,
        json!([
            {"kind": "untracked", "transitMode": "walk", "originName": "Home",
             "destinationName": "Bbb", "plannedDeparture": london(date, 7, 25),
             "plannedArrival": london(date, 7, 35)},
            tram(STOP_B, STOP_A, london(date, 7, 40), london(date, 8, 10)),
            {"trainUid": "TT0001", "serviceDate": DAY1, "originCrs": "ZZT", "destinationCrs": "ZTC"},
        ]),
    )
    .await
}

async fn repeat(
    router: &axum::Router,
    token: &str,
    journey: i64,
    query: &str,
) -> (StatusCode, Value) {
    let uri = format!("/Journeys/{journey}/repeat?{query}");
    call(router, "GET", &uri, token, None).await
}

fn modes(option: &Value) -> Vec<&str> {
    option["legs"]
        .as_array()
        .expect("legs")
        .iter()
        .map(|leg| leg["transitMode"].as_str().unwrap_or("train"))
        .collect()
}

#[tokio::test]
#[ignore = "requires a live database: DATABASE_URL"]
async fn a_tram_to_the_train_repeats_and_what_it_answers_can_be_saved() {
    let pool = connect().await;
    let (_cleanup, token) = setup(&pool).await;
    seed_trams(&pool, false).await;
    let _switch = crate::data::transit_planning::set_switch_for_tests(&[NETWORK]);
    let _now = crate::routes::pin_london_now_for_tests(london(day(DAY1), 6, 0));
    let router = router(pool.clone());
    let journey = save_tram_first(&router, &token).await;
    let next = day(DAY2);

    let (status, body) = repeat(&router, &token, journey, &format!("date={DAY2}")).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["status"], "planned", "{body}");
    // The first ride's time, not the train's.
    assert_eq!(body["originalTime"], "07:40", "{body}");
    assert_eq!(body["time"], "07:40", "{body}");
    assert_eq!(body["reason"], "usual", "{body}");
    let choice = &body["choice"];
    assert_eq!(modes(choice), ["walk", "tram", "walk", "train"], "{body}");
    assert_eq!(uids(choice), ["TT0001"], "{body}");
    // The last tram that makes the train, with the walk moved to it.
    let ride = &choice["legs"][1];
    assert_eq!(
        ride["plannedDeparture"],
        json!(london(next, 7, 50)),
        "{body}"
    );
    assert_eq!(
        choice["legs"][0]["plannedArrival"],
        json!(london(next, 7, 45)),
        "{body}"
    );
    assert_eq!(ride["transitNetwork"], NETWORK);
    assert_eq!(ride["transitLineId"], "blue");
    assert_eq!(ride["headsign"], "Aaa");
    assert_eq!(ride["originStopId"], STOP_B);
    assert_eq!(ride["destinationStopId"], STOP_A);
    assert!(choice["legs"][2].get("transitNetwork").is_none(), "{body}");
    assert_eq!(choice["legs"][2]["originName"], "Aaa", "{body}");
    // One option for each train, not one for each tram.
    let others: Vec<_> = body["alternatives"]
        .as_array()
        .unwrap()
        .iter()
        .map(uids)
        .collect();
    assert_eq!(others, [["TT0002"]], "{body}");

    // Saved, and repeated again: the same answer.
    let again = save(&router, &token, request_legs(choice)).await;
    let (_, second) = repeat(&router, &token, again, &format!("date={DAY2}")).await;
    assert_eq!(second["reason"], "usual", "{second}");
    assert_eq!(second["choice"], *choice, "{second}");
    // No tram became a train.
    let (trams,): (i64,) =
        sqlx::query_as("SELECT COUNT(*) FROM trains WHERE train_uid LIKE 'test-%'")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(trams, 0);

    // Half an hour later the same operator's train 50 minutes on is meant.
    let (_, body) = repeat(&router, &token, journey, &format!("date={DAY2}&time=08:10")).await;
    assert_eq!(body["reason"], "same_operator", "{body}");
    assert_eq!(uids(&body["choice"]), ["TT0002"], "{body}");
}

#[tokio::test]
#[ignore = "requires a live database: DATABASE_URL"]
async fn a_tram_journey_repeats_for_those_who_can_read_it() {
    use crate::routes::delegated_db_tests::{Auth, grant, harness, send, token as bearer_token};
    let pool = connect().await;
    let (_cleanup, token) = setup(&pool).await;
    seed_trams(&pool, false).await;
    let _switch = crate::data::transit_planning::set_switch_for_tests(&[NETWORK]);
    let viewer = seed_user(&pool, VIEWER).await;
    let other = seed_user(&pool, OTHER).await;
    let _now = crate::routes::pin_london_now_for_tests(london(day(DAY1), 6, 0));
    let router = router(pool.clone());
    let journey = save_tram_first(&router, &token).await;
    let query = format!("date={DAY2}");
    let (_, own) = repeat(&router, &token, journey, &query).await;
    let (status, _) = repeat(&router, &viewer, journey, &query).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    share(&pool, journey).await;
    let (status, shared) = repeat(&router, &viewer, journey, &query).await;
    assert_eq!((status, &shared), (StatusCode::OK, &own));
    let (status, _) = repeat(&router, &other, journey, &query).await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    let h = harness(pool.clone()).await;
    grant(&h, &token, &["journeys:read"]).await;
    let bearer = bearer_token(&h, USER, "journeys:read", 0);
    let uri = format!("/Journeys/{journey}/repeat?{query}");
    let reply = send(&h, "GET", &uri, &Auth::Bearer(&bearer), None, &[]).await;
    assert_eq!(reply.status, StatusCode::OK, "{}", reply.text);
    assert_eq!(reply.json(), own);

    let _users = crate::routes::trips::hold_request_slots().await;
    let (status, _) = repeat(&router, &token, journey, &query).await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
}

#[tokio::test]
#[ignore = "requires a live database: DATABASE_URL"]
async fn a_tram_journey_without_its_timetable_is_not_planned() {
    let pool = connect().await;
    let (_cleanup, token) = setup(&pool).await;
    seed_trams(&pool, false).await;
    let switch = crate::data::transit_planning::set_switch_for_tests(&[NETWORK]);
    let _now = crate::routes::pin_london_now_for_tests(london(day(DAY1), 6, 0));
    let router = router(pool.clone());
    let journey = save_tram_first(&router, &token).await;
    let only_tram = save(
        &router,
        &token,
        json!([tram(
            STOP_B,
            STOP_A,
            london(day(DAY1), 7, 40),
            london(day(DAY1), 8, 10)
        )]),
    )
    .await;
    let rail = save_journey(&router, &token).await;
    let query = format!("date={DAY2}");

    // Trains are published that day, trams aren't.
    let (_, body) = repeat(&router, &token, journey, &format!("date={DIRECT_ONLY}")).await;
    assert_eq!(body["status"], "pending", "{body}");
    let (_, body) = repeat(&router, &token, only_tram, &format!("date={DIRECT_ONLY}")).await;
    assert_eq!(body["status"], "pending", "{body}");
    let (_, rail_on) = repeat(&router, &token, rail, &query).await;
    assert_eq!(rail_on["status"], "planned", "{rail_on}");

    drop(switch);
    let _switch = crate::data::transit_planning::set_switch_for_tests(&[]);
    let (status, body) = repeat(&router, &token, journey, &query).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["status"], "unsupported", "{body}");
    assert_eq!(body["unsupported"], "transit", "{body}");
    assert_eq!(body["originalTime"], Value::Null, "{body}");
    let (_, body) = repeat(&router, &token, only_tram, &query).await;
    assert_eq!(body["status"], "unsupported", "{body}");
    assert_eq!(body["unsupported"], "transit", "{body}");
    // A journey with trains only is the same with the network on or off.
    let (_, rail_off) = repeat(&router, &token, rail, &query).await;
    assert_eq!(rail_off, rail_on);
}

/// A journey with no train is planned again from the time of its first ride,
/// saved again and moved, by those who may (DS-1216).
#[tokio::test]
#[ignore = "requires a live database: DATABASE_URL"]
async fn a_journey_with_only_a_tram_repeats_and_moves() {
    use crate::routes::delegated_db_tests::{Auth, grant, harness, send, token as bearer_token};
    let pool = connect().await;
    let (_cleanup, token) = setup(&pool).await;
    seed_trams(&pool, false).await;
    let _switch = crate::data::transit_planning::set_switch_for_tests(&[NETWORK]);
    let viewer = seed_user(&pool, VIEWER).await;
    let other = seed_user(&pool, OTHER).await;
    let _now = crate::routes::pin_london_now_for_tests(london(day(DAY1), 6, 0));
    let router = router(pool.clone());
    let (date, next) = (day(DAY1), day(DAY2));
    let journey = save(
        &router,
        &token,
        json!([
            {"kind": "untracked", "transitMode": "walk", "originName": "Home",
             "destinationName": "Bbb", "plannedDeparture": london(date, 7, 25),
             "plannedArrival": london(date, 7, 35)},
            tram(STOP_B, STOP_A, london(date, 7, 40), london(date, 8, 10)),
        ]),
    )
    .await;

    let query = format!("date={DAY2}");
    let (status, body) = repeat(&router, &token, journey, &query).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["status"], "planned", "{body}");
    assert_eq!(body["originalTime"], "07:40", "{body}");
    // No train to be the usual one: the first there.
    assert_eq!(body["reason"], "best", "{body}");
    let choice = &body["choice"];
    assert_eq!(modes(choice), ["walk", "tram"], "{body}");
    let ride = &choice["legs"][1];
    assert_eq!(ride["plannedDeparture"], json!(london(next, 7, 40)));
    assert_eq!(ride["transitNetwork"], NETWORK, "{body}");
    assert_eq!(
        choice["legs"][0]["plannedArrival"],
        json!(london(next, 7, 35))
    );
    let later: Vec<&Value> = body["alternatives"]
        .as_array()
        .unwrap()
        .iter()
        .map(|option| &option["legs"][1]["plannedDeparture"])
        .collect();
    assert_eq!(
        later,
        [
            &json!(london(next, 7, 50)),
            &json!(london(next, 8, 0)),
            &json!(london(next, 8, 10)),
            &json!(london(next, 8, 20))
        ],
        "{body}"
    );

    // Saved, and planned again: the same answer.
    let again = save(&router, &token, request_legs(choice)).await;
    let (_, second) = repeat(&router, &token, again, &query).await;
    assert_eq!(second["choice"], *choice, "{second}");

    // The owner, a group it is shared with, and an app of the owner's.
    let (status, _) = repeat(&router, &viewer, journey, &query).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    share(&pool, journey).await;
    let (status, shared) = repeat(&router, &viewer, journey, &query).await;
    assert_eq!((status, &shared), (StatusCode::OK, &body));
    let (status, _) = repeat(&router, &other, journey, &query).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let h = harness(pool.clone()).await;
    grant(&h, &token, &["journeys:read"]).await;
    let bearer = bearer_token(&h, USER, "journeys:read", 0);
    let uri = format!("/Journeys/{journey}/repeat?{query}");
    let reply = send(&h, "GET", &uri, &Auth::Bearer(&bearer), None, &[]).await;
    assert_eq!(reply.status, StatusCode::OK, "{}", reply.text);
    assert_eq!(reply.json(), body);

    // Moved to a later tram that day.
    let (_, preview) = repeat(
        &router,
        &token,
        journey,
        &format!("date={DAY1}&time=08:15&basis=current"),
    )
    .await;
    assert_eq!(
        preview["choice"]["legs"][1]["plannedDeparture"],
        json!(london(date, 8, 20)),
        "{preview}"
    );
    let (status, moved) = call(
        &router,
        "POST",
        &format!("/Journeys/{journey}/move"),
        &token,
        Some(json!({"legs": request_legs(&preview["choice"])})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{moved}");
    assert!(moved.get("timetableNotSaved").is_none(), "{moved}");
}

/// What a regular journey asks of its trains isn't asked of a day with none.
#[tokio::test]
#[ignore = "requires a live database: DATABASE_URL"]
async fn a_regular_journeys_train_options_leave_a_tram_only_day_alone() {
    let pool = connect().await;
    let (_cleanup, token) = setup(&pool).await;
    seed_trams(&pool, false).await;
    let _switch = crate::data::transit_planning::set_switch_for_tests(&[NETWORK]);
    let _now = crate::routes::pin_london_now_for_tests(london(day(DAY1), 6, 0));
    let router = router(pool.clone());
    let date = day(DAY1);
    let ride = tram(STOP_B, STOP_A, london(date, 7, 40), london(date, 8, 10));
    let journey = save(&router, &token, json!([ride])).await;
    let query = format!("date={DAY2}");
    let (_, plain) = repeat(&router, &token, journey, &query).await;
    assert_eq!(plain["status"], "planned", "{plain}");

    let template: i64 =
        sqlx::query_scalar("INSERT INTO journey_templates (user_id) VALUES ($1) RETURNING id")
            .bind(USER)
            .fetch_one(&pool)
            .await
            .expect("template");
    exec(
        &pool,
        &format!("UPDATE journeys SET source_template_id = {template} WHERE id = {journey}"),
    )
    .await;
    for options in [
        json!({"operator": "SW"}),
        json!({"via": "ZTB"}),
        json!({"avoid": "ZZT"}),
        json!({"waypoints": "ZTB"}),
    ] {
        sqlx::query("UPDATE journey_templates SET plan_options = $2 WHERE id = $1")
            .bind(template)
            .bind(&options)
            .execute(&pool)
            .await
            .expect("options");
        let (status, body) = repeat(&router, &token, journey, &query).await;
        assert_eq!((status, &body), (StatusCode::OK, &plain), "{options}");
    }
}

/// TT0003 to ZZT, the 07:00 tram and TB0001 from ZTB: it goes the same way
/// again, except when that is the long way round; and it moves.
#[tokio::test]
#[ignore = "requires a live database: DATABASE_URL"]
async fn a_tram_between_two_trains_repeats_and_moves() {
    let pool = connect().await;
    let (_cleanup, token) = setup(&pool).await;
    seed_trams(&pool, true).await;
    let _switch = crate::data::transit_planning::set_switch_for_tests(&[NETWORK]);
    let _now = crate::routes::pin_london_now_for_tests(london(day(DAY1), 6, 0));
    let router = router(pool.clone());
    let journey = save_tram_between(&router, &token).await;

    let (_, body) = repeat(
        &router,
        &token,
        journey,
        &format!("date={DAY2}&basis=current"),
    )
    .await;
    assert_eq!(body["reason"], "usual", "{body}");
    assert_eq!(body["via"], json!(["ZZT", "ZTB"]), "{body}");
    assert_eq!(uids(&body["choice"]), ["TT0003", "TB0001"], "{body}");
    assert_eq!(
        modes(&body["choice"]),
        ["train", "walk", "tram", "walk", "train"],
        "{body}"
    );
    let legs = body["choice"]["legs"].as_array().unwrap();
    for pair in legs.windows(2) {
        let end = pair[0].get("arrival").unwrap_or(&pair[0]["plannedArrival"]);
        let start = pair[1]
            .get("departure")
            .unwrap_or(&pair[1]["plannedDeparture"]);
        let at = |value: &Value| value.as_str().unwrap().parse::<DateTime<Utc>>().unwrap();
        assert!(at(end) <= at(start), "{body}");
    }

    // From 06:55, TT0004, the 08:00 bus and TB0002 are there at 09:20; the
    // direct train is there at 08:40.
    let (_, later) = repeat(&router, &token, journey, &format!("date={DAY2}&time=06:55")).await;
    assert_eq!(later["reason"], "best", "{later}");
    assert_eq!(later["via"], json!([]), "{later}");
    assert_eq!(uids(&later["choice"]), ["TD0001"], "{later}");
    // The way through the usual changes is still the first one offered.
    assert_eq!(
        uids(&later["alternatives"][0]),
        ["TT0004", "TB0002"],
        "{later}"
    );

    let (status, moved) = call(
        &router,
        "POST",
        &format!("/Journeys/{journey}/move"),
        &token,
        Some(json!({"legs": request_legs(&body["choice"])})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{moved}");
    let saved: Vec<(Option<String>,)> = sqlx::query_as(
        "SELECT transit_line_id FROM journey_legs WHERE journey_id = $1 ORDER BY leg_order",
    )
    .bind(journey)
    .fetch_all(&pool)
    .await
    .unwrap();
    let lines: Vec<_> = saved.iter().map(|(line,)| line.as_deref()).collect();
    assert_eq!(lines, [None, None, Some("blue"), None, None]);
}

/// TT0003 to ZZT, the 07:00 tram and TB0001, saved on `DAY1` (see
/// `a_tram_between_two_trains_repeats_and_moves`).
async fn save_tram_between(router: &axum::Router, token: &str) -> i64 {
    let date = day(DAY1);
    save(
        router,
        token,
        json!([
            {"trainUid": "TT0003", "serviceDate": DAY1, "originCrs": "ZTA", "destinationCrs": "ZZT"},
            tram(STOP_A, STOP_B, london(date, 7, 0), london(date, 7, 30)),
            {"trainUid": "TB0001", "serviceDate": DAY1, "originCrs": "ZTB", "destinationCrs": "ZTC"},
        ]),
    )
    .await
}

/// Lifts the planning slot limit when a test ends, or fails.
struct SlotLimit;

impl Drop for SlotLimit {
    fn drop(&mut self) {
        crate::routes::trips::limit_request_slots_for_tests(None);
    }
}

/// Every slot busy when the second attempt starts: the first one's answer
/// stands. While it is still searching, a busy slot is a 503.
#[tokio::test]
#[ignore = "requires a live database: DATABASE_URL"]
async fn a_busy_second_attempt_keeps_what_the_first_found() {
    use crate::routes::trips::limit_request_slots_for_tests as limit;
    let pool = connect().await;
    let (_cleanup, token) = setup(&pool).await;
    seed_trams(&pool, true).await;
    let _switch = crate::data::transit_planning::set_switch_for_tests(&[NETWORK]);
    let _now = crate::routes::pin_london_now_for_tests(london(day(DAY1), 6, 0));
    let router = router(pool.clone());
    let journey = save_tram_between(&router, &token).await;
    let query = format!("date={DAY2}&time=06:55");

    let _limit = SlotLimit;
    limit(Some(12));
    let (status, body) = repeat(&router, &token, journey, &query).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(uids(&body["choice"]), ["TD0001"], "{body}");
    let searches = 12 - limit(None).unwrap();

    let mut answers = Vec::new();
    for slots in 0..searches {
        limit(Some(slots));
        let (status, body) = repeat(&router, &token, journey, &query).await;
        if status == StatusCode::OK {
            answers.push(body);
        } else {
            assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{body}");
            assert!(answers.is_empty(), "busy again with {slots} slots");
        }
    }
    let first = answers.first().expect("an answer from the first attempt");
    assert_eq!(first["status"], "planned", "{first}");
    assert_eq!(first["reason"], "best", "{first}");
    assert_eq!(first["via"], json!(["ZZT", "ZTB"]), "{first}");
    assert_eq!(uids(&first["choice"]), ["TT0004", "TB0002"], "{first}");
}

/// Four trains go before the usual one, each with a tram of its own: the
/// first departures don't reach it, the search near its own time does.
#[tokio::test]
#[ignore = "requires a live database: DATABASE_URL"]
async fn the_usual_train_is_found_behind_frequent_trams() {
    use crate::routes::trips::limit_request_slots_for_tests as limit;
    let pool = connect().await;
    let (_cleanup, token) = setup(&pool).await;
    seed_trams(&pool, false).await;
    seed_trains(
        &pool,
        DAY2,
        &[
            ("TT0011", "ZZTEST", "TRPTSC", "08:20", "08:50", "SW"),
            ("TT0012", "ZZTEST", "TRPTSC", "08:40", "09:10", "SW"),
            ("TT0013", "ZZTEST", "TRPTSC", "08:50", "09:20", "SW"),
        ],
    )
    .await;
    let _switch = crate::data::transit_planning::set_switch_for_tests(&[NETWORK]);
    let _now = crate::routes::pin_london_now_for_tests(london(day(DAY1), 6, 0));
    let router = router(pool.clone());
    let date = day(DAY1);
    let journey = save(
        &router,
        &token,
        json!([
            tram(STOP_B, STOP_A, london(date, 7, 40), london(date, 8, 10)),
            {"trainUid": "TT0002", "serviceDate": DAY1, "originCrs": "ZZT", "destinationCrs": "ZTC"},
        ]),
    )
    .await;

    let _limit = SlotLimit;
    limit(Some(12));
    let (status, body) = repeat(&router, &token, journey, &format!("date={DAY2}")).await;
    let searches = 12 - limit(None).unwrap();
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["reason"], "usual", "{body}");
    assert_eq!(uids(&body["choice"]), ["TT0002"], "{body}");
    // One attempt, no more searches than before.
    assert!(searches <= 6, "{searches} of them");
    let alternatives = body["alternatives"].as_array().unwrap();
    assert!(!alternatives.is_empty(), "{body}");
}

/// The 00:10 tram and a train at 00:55, both last night's: found again in
/// that service date, and never answered with the morning's.
#[tokio::test]
#[ignore = "requires a live database: DATABASE_URL"]
async fn a_tram_after_midnight_repeats_in_the_night_before() {
    let pool = connect().await;
    let (_cleanup, token) = setup(&pool).await;
    seed_trams(&pool, true).await;
    seed_trains(
        &pool,
        DAY1,
        &[("TN0001", "TRPTSB", "TRPTSC", "00:55", "01:15", "SN")],
    )
    .await;
    exec(
        &pool,
        &format!(
            "UPDATE schedule_calling_points_full SET day_offset = 1 \
             WHERE service_date = '{DAY1}' AND uid = 'TN0001'"
        ),
    )
    .await;
    let _switch = crate::data::transit_planning::set_switch_for_tests(&[NETWORK]);
    let _now = crate::routes::pin_london_now_for_tests(london(day("2099-08-03"), 12, 0));
    let router = router(pool.clone());
    let night = day(DAY2);
    let journey = save(
        &router,
        &token,
        json!([
            tram(STOP_A, STOP_B, london(night, 0, 10), london(night, 0, 40)),
            {"trainUid": "TN0001", "serviceDate": DAY1, "originCrs": "ZTB", "destinationCrs": "ZTC"},
        ]),
    )
    .await;

    let (status, body) = repeat(&router, &token, journey, &format!("date={DAY2}")).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["originalTime"], "00:10", "{body}");
    assert_eq!(body["reason"], "usual", "{body}");
    let choice = &body["choice"];
    assert_eq!(uids(choice), ["TN0001"], "{body}");
    assert_eq!(choice["departure"], json!(london(night, 0, 10)), "{body}");
    assert_eq!(choice["arrival"], json!(london(night, 1, 15)), "{body}");
    let train = choice["legs"].as_array().unwrap().last().unwrap();
    assert_eq!(train["serviceDate"], DAY1, "{body}");

    // The night before DAY1 has no timetable; its first tram is at 06:00.
    let (_, body) = repeat(&router, &token, journey, &format!("date={DAY1}")).await;
    assert_eq!(body["status"], "no_service", "{body}");
    assert_eq!(body["choice"], Value::Null, "{body}");
    // What was found is still offered: the 07:00 tram, the last that makes
    // the same train as the 06:00 one.
    let others = body["alternatives"].as_array().unwrap();
    let first = others.first().expect("an alternative");
    assert_eq!(first["departure"], json!(london(day(DAY1), 7, 0)), "{body}");
    assert_eq!(uids(first), ["TB0001"], "{body}");
    assert_eq!(first["legs"][0]["transitMode"], "tram", "{body}");
}

/// Nothing is found on a day the tram between two trains has no timetable
/// for yet: that is `pending`. With trains only it is `no_service`.
#[tokio::test]
#[ignore = "requires a live database: DATABASE_URL"]
async fn a_tram_between_two_trains_with_no_timetable_yet_is_pending() {
    let pool = connect().await;
    let (_cleanup, token) = setup(&pool).await;
    seed_trams(&pool, true).await;
    let switch = crate::data::transit_planning::set_switch_for_tests(&[NETWORK]);
    let _now = crate::routes::pin_london_now_for_tests(london(day(DAY1), 6, 0));
    let router = router(pool.clone());
    let journey = save_tram_between(&router, &token).await;
    let rail = save_journey(&router, &token).await;
    // After that day's only train.
    let query = format!("date={DIRECT_ONLY}&time=08:00");

    let (_, body) = repeat(&router, &token, journey, &query).await;
    assert_eq!(body["status"], "pending", "{body}");
    let (_, body) = repeat(&router, &token, rail, &query).await;
    assert_eq!(body["status"], "no_service", "{body}");
    let (_, body) = repeat(&router, &token, journey, &format!("date={DIRECT_ONLY}")).await;
    assert_eq!(uids(&body["choice"]), ["TD0001"], "{body}");
    // Switched off, its timetable isn't coming.
    drop(switch);
    let _switch = crate::data::transit_planning::set_switch_for_tests(&[]);
    let (_, body) = repeat(&router, &token, journey, &query).await;
    assert_eq!(body["status"], "no_service", "{body}");
}

/// What is missing only explains `pending`, so failing to read it is no
/// reason to fail the answer.
#[tokio::test]
async fn a_missing_timetable_that_cannot_be_read_is_not_listed() {
    let pool = PgPool::connect_lazy("postgres://localhost/unused").expect("lazy pool");
    pool.close().await;
    let app = crate::test_support::inert_app(pool);
    let date = day(DAY1);
    assert_eq!(super::missing_timetables(&app, date, date, &[]).await, []);
}

/// `pending` says which timetables are missing, and why (DS-1219). The
/// trams' runs to `DAY2`.
#[tokio::test]
#[ignore = "requires a live database: DATABASE_URL"]
async fn a_pending_answer_says_which_timetable_is_missing() {
    let pool = connect().await;
    let (_cleanup, token) = setup(&pool).await;
    seed_trams(&pool, true).await;
    let _switch = crate::data::transit_planning::set_switch_for_tests(&[NETWORK]);
    let morning = london(day(DAY1), 6, 0);
    let now = crate::routes::pin_london_now_for_tests(morning);
    let router = router(pool.clone());
    let first = save_tram_first(&router, &token).await;
    let between = save_tram_between(&router, &token).await;
    let rail = save_journey(&router, &token).await;
    let missing = async |journey: i64, query: &str, status: &str| {
        let (_, body) = repeat(&router, &token, journey, query).await;
        assert_eq!(body["status"], status, "{body}");
        body["missing"].clone()
    };
    let trains = json!({"network": null, "reason": "not_out_yet"});
    let trams = |reason: &str| json!({"network": NETWORK, "reason": reason});

    let unpublished = format!("date={UNPUBLISHED}");
    let no_trams = format!("date={DIRECT_ONLY}");
    // After that day's only train.
    let no_way = format!("date={DIRECT_ONLY}&time=08:00");
    assert_eq!(
        missing(rail, &unpublished, "pending").await,
        json!([trains])
    );
    assert_eq!(
        missing(first, &unpublished, "pending").await,
        json!([trains, trams("not_out_yet")])
    );
    assert_eq!(
        missing(first, &no_trams, "pending").await,
        json!([trams("not_out_yet")])
    );
    assert_eq!(
        missing(between, &no_way, "pending").await,
        json!([trams("not_out_yet")])
    );
    // Nothing is missing from any other answer.
    let planned = format!("date={DAY2}");
    assert_eq!(missing(first, &planned, "planned").await, json!([]));
    assert_eq!(missing(rail, &no_way, "no_service").await, json!([]));

    // The trams' last day has gone: no other day will do either.
    drop(now);
    let now = crate::routes::pin_london_now_for_tests(london(day(DIRECT_ONLY), 6, 0));
    assert_eq!(
        missing(first, &no_trams, "pending").await,
        json!([trams("ended")])
    );

    // A day in the middle that has none, and no timetable at all.
    drop(now);
    let _now = crate::routes::pin_london_now_for_tests(morning);
    let owner = ds_store::test_support::schedule_fixture_pool(&pool).await;
    exec(
        &owner,
        &format!(
            "UPDATE transit_service_days SET service_date = '{RENAMED}' \
             WHERE network = '{NETWORK}' AND service_date = '{DAY2}'"
        ),
    )
    .await;
    exec(
        &owner,
        &format!(
            "UPDATE transit_feed_versions SET horizon_to = '{RENAMED}' WHERE network = '{NETWORK}'"
        ),
    )
    .await;
    exec(
        &owner,
        &format!("UPDATE transit_networks SET activated_at = now() WHERE network = '{NETWORK}'"),
    )
    .await;
    assert_eq!(
        missing(first, &no_trams, "pending").await,
        json!([trams("absent")])
    );
    exec(
        &owner,
        &format!(
            "UPDATE transit_networks SET active_feed_version = NULL WHERE network = '{NETWORK}'"
        ),
    )
    .await;
    assert_eq!(
        missing(between, &no_way, "pending").await,
        json!([trams("absent")])
    );
}

/// By day, a train over three hours after the time asked for is still the
/// answer.
#[tokio::test]
#[ignore = "requires a live database: DATABASE_URL"]
async fn a_rare_daytime_train_is_still_the_answer() {
    let pool = connect().await;
    let (_cleanup, token) = setup(&pool).await;
    seed_trams(&pool, true).await;
    seed_trains(
        &pool,
        DAY2,
        &[
            ("TD0002", "TRPTSA", "TRPTSC", "12:00", "12:50", "GW"),
            ("TD0003", "TRPTSA", "TRPTSC", "15:00", "15:50", "GW"),
        ],
    )
    .await;
    let _switch = crate::data::transit_planning::set_switch_for_tests(&[NETWORK]);
    let _now = crate::routes::pin_london_now_for_tests(london(day(DAY1), 6, 0));
    let router = router(pool.clone());
    let journey = save_tram_between(&router, &token).await;

    let (status, body) = repeat(&router, &token, journey, &format!("date={DAY2}&time=08:45")).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["status"], "planned", "{body}");
    assert_eq!(body["reason"], "best", "{body}");
    assert_eq!(uids(&body["choice"]), ["TD0002"], "{body}");
    assert_eq!(
        body["choice"]["departure"],
        json!(london(day(DAY2), 12, 0)),
        "{body}"
    );
    assert_eq!(uids(&body["alternatives"][0]), ["TD0003"], "{body}");
}

/// Makes `journey` a day of a regular journey with `options` and `usual`.
async fn regular_day(pool: &PgPool, journey: i64, options: &Value, usual: Option<&Value>) {
    sqlx::query(
        "WITH template AS (INSERT INTO journey_templates \
                               (user_id, origin_crs, destination_crs, target_kind, target_time, \
                                plan_options, usual_itinerary) \
                           VALUES ($1, 'ZTA', 'ZTC', 'depart_after', '07:50', $2, $3) \
                           RETURNING id) \
         UPDATE journeys SET source_template_id = (SELECT id FROM template) WHERE id = $4",
    )
    .bind(USER)
    .bind(options)
    .bind(usual)
    .bind(journey)
    .execute(pool)
    .await
    .expect("a regular journey's day");
}

/// A direct journey repeats within its regular journey's limit on changes, on
/// a day with a faster way that has one, and says when the limit left ways
/// out. A usual itinerary with more changes raises it.
#[tokio::test]
#[ignore = "requires a live database: DATABASE_URL"]
async fn a_regular_journeys_limit_on_changes_is_kept() {
    let pool = connect().await;
    let (_cleanup, token) = setup(&pool).await;
    let _now = crate::routes::pin_london_now_for_tests(london(day(DAY1), 6, 0));
    let router = router(pool.clone());
    let one = json!({"legs": [
        {"kind": "train", "trainUid": "TD0001", "atocCode": "GW", "originCrs": "ZTA",
         "destinationCrs": "ZTC", "departs": "07:52"}
    ]});
    let two = json!({"legs": [
        {"kind": "train", "trainUid": "TA0001", "atocCode": "SW", "originCrs": "ZTA",
         "destinationCrs": "ZTB", "departs": "07:50"},
        {"kind": "train", "trainUid": "TB0001", "atocCode": "SN", "originCrs": "ZTB",
         "destinationCrs": "ZTC", "departs": "08:30"}
    ]});
    let faster = ["TA9001", "TB0001"].as_slice();
    // The limit, the day, its choice and the limit it names.
    for (limit, usual, date, chosen, named) in [
        (Value::Null, &one, SLOW_DIRECT, faster, Value::Null),
        (json!(1), &one, SLOW_DIRECT, faster, Value::Null),
        (json!(0), &one, SLOW_DIRECT, ["TD0002"].as_slice(), json!(0)),
        (json!(0), &one, RENAMED, [].as_slice(), json!(0)),
        (json!(0), &two, RENAMED, faster, Value::Null),
        // A later train has a change; the one shown is the fastest.
        (json!(0), &one, DAY2, ["TD0001"].as_slice(), Value::Null),
    ] {
        for transit in ["false", "true"] {
            let case = format!(
                "{limit}, {}, {date}, {transit}",
                usual["legs"][0]["trainUid"]
            );
            let journey = save(
                &router,
                &token,
                json!([{"trainUid": "TD0001", "serviceDate": DAY1, "originCrs": "ZTA",
                        "destinationCrs": "ZTC"}]),
            )
            .await;
            let options = json!({"maxChanges": limit, "transit": transit});
            regular_day(&pool, journey, &options, Some(usual)).await;

            for basis in ["booked", "current"] {
                let query = format!("date={date}&basis={basis}");
                let (status, body) = repeat(&router, &token, journey, &query).await;
                assert_eq!(status, StatusCode::OK, "{case}: {body}");
                let alternatives = body["alternatives"].as_array().unwrap();
                if chosen.is_empty() {
                    assert_eq!(body["status"], "no_service", "{case}: {body}");
                    assert!(alternatives.is_empty(), "{case}: {body}");
                    assert_eq!(body["changeLimit"], named, "{case}: {body}");
                    continue;
                }
                assert_eq!(body["status"], "planned", "{case}: {body}");
                assert_eq!(uids(&body["choice"]), chosen, "{case}: {body}");
                assert_eq!(body["changeLimit"], named, "{case}: {body}");
                if named == 0 {
                    assert!(
                        alternatives.iter().all(|option| option["changeCount"] == 0),
                        "{case}: {body}"
                    );
                }
            }
        }
    }
}

/// A journey with more changes than the limit repeats as it was, a tram among
/// its rides or not.
#[tokio::test]
#[ignore = "requires a live database: DATABASE_URL"]
async fn a_journeys_own_changes_are_within_its_limit() {
    let pool = connect().await;
    let (_cleanup, token) = setup(&pool).await;
    seed_trams(&pool, false).await;
    let _switch = crate::data::transit_planning::set_switch_for_tests(&[NETWORK]);
    let _now = crate::routes::pin_london_now_for_tests(london(day(DAY1), 6, 0));
    let router = router(pool.clone());
    for (journey, chosen) in [
        (
            save_journey(&router, &token).await,
            ["TA0001", "TB0001"].as_slice(),
        ),
        (
            save_tram_first(&router, &token).await,
            ["TT0001"].as_slice(),
        ),
    ] {
        regular_day(&pool, journey, &json!({"maxChanges": 0}), None).await;
        let (_, body) = repeat(&router, &token, journey, &format!("date={DAY2}")).await;
        assert_eq!(body["reason"], "usual", "{body}");
        assert_eq!(uids(&body["choice"]), chosen, "{body}");
        assert_eq!(body["changeLimit"], Value::Null, "{body}");
    }
}

/// Nothing by way of the usual change is within the limit, but the direct train
/// is, and is the fastest: the limit isn't named. From after it, no way there
/// is within the limit.
#[tokio::test]
#[ignore = "requires a live database: DATABASE_URL"]
async fn a_limit_that_left_out_nothing_faster_is_not_named() {
    let pool = connect().await;
    let (_cleanup, token) = setup(&pool).await;
    let _now = crate::routes::pin_london_now_for_tests(london(day(DAY1), 6, 0));
    let router = router(pool.clone());
    let journey = save_journey(&router, &token).await;
    regular_day(&pool, journey, &json!({"maxChanges": 1}), None).await;

    let (_, body) = repeat(&router, &token, journey, &format!("date={LONG_WAY}")).await;
    assert_eq!(body["status"], "planned", "{body}");
    assert_eq!(body["via"], json!([]), "{body}");
    assert_eq!(uids(&body["choice"]), ["TD0001"], "{body}");
    assert_eq!(body["changeLimit"], Value::Null, "{body}");

    let later = format!("date={LONG_WAY}&time=07:58");
    let (_, body) = repeat(&router, &token, journey, &later).await;
    assert_eq!(body["status"], "no_service", "{body}");
    assert_eq!(body["alternatives"], json!([]), "{body}");
    assert_eq!(body["changeLimit"], 1, "{body}");
}

/// A weekday's own usual itinerary raises the limit on that weekday, as it does
/// for the plan sweep, and on no other.
#[tokio::test]
#[ignore = "requires a live database: DATABASE_URL"]
async fn a_weekdays_own_usual_itinerary_raises_the_limit() {
    let pool = connect().await;
    let (_cleanup, token) = setup(&pool).await;
    let _now = crate::routes::pin_london_now_for_tests(london(day(DAY1), 6, 0));
    let router = router(pool.clone());
    let journey = save(
        &router,
        &token,
        json!([{"trainUid": "TD0001", "serviceDate": DAY1, "originCrs": "ZTA",
                "destinationCrs": "ZTC"}]),
    )
    .await;
    regular_day(&pool, journey, &json!({"maxChanges": 0}), None).await;
    let two = json!({"legs": [
        {"kind": "train", "trainUid": "TA0001", "atocCode": "SW", "originCrs": "ZTA",
         "destinationCrs": "ZTB", "departs": "07:50"},
        {"kind": "train", "trainUid": "TB0001", "atocCode": "SN", "originCrs": "ZTB",
         "destinationCrs": "ZTC", "departs": "08:30"}
    ]});
    sqlx::query(
        "INSERT INTO journey_template_day_overrides \
             (template_id, weekday, target_kind, target_time, target_day_offset, usual_itinerary) \
         SELECT source_template_id, EXTRACT(ISODOW FROM $2::date)::smallint, 'depart_after', \
                '07:50', 0, $3 \
         FROM journeys WHERE id = $1",
    )
    .bind(journey)
    .bind(day(RENAMED))
    .bind(&two)
    .execute(&pool)
    .await
    .expect("a weekday's own");

    let (_, body) = repeat(&router, &token, journey, &format!("date={RENAMED}")).await;
    assert_eq!(uids(&body["choice"]), ["TA9001", "TB0001"], "{body}");
    assert_eq!(body["changeLimit"], Value::Null, "{body}");

    let (_, body) = repeat(&router, &token, journey, &format!("date={SLOW_DIRECT}")).await;
    assert_eq!(uids(&body["choice"]), ["TD0002"], "{body}");
    assert_eq!(body["changeLimit"], 0, "{body}");
}

/// Late in the day the direct train has left: the limit is why there is nothing
/// to show, as a later way has a change.
#[tokio::test]
#[ignore = "requires a live database: DATABASE_URL"]
async fn a_train_that_has_left_does_not_hide_the_limit() {
    let pool = connect().await;
    let (_cleanup, token) = setup(&pool).await;
    let router = router(pool.clone());
    let direct = json!([{"trainUid": "TD0001", "serviceDate": DAY1, "originCrs": "ZTA",
                         "destinationCrs": "ZTC"}]);
    let journey = {
        let _now = crate::routes::pin_london_now_for_tests(london(day(DAY1), 6, 0));
        save(&router, &token, direct).await
    };
    regular_day(&pool, journey, &json!({"maxChanges": 0}), None).await;

    let _now = crate::routes::pin_london_now_for_tests(london(day(DAY2), 7, 55));
    let (_, body) = repeat(&router, &token, journey, &format!("date={DAY2}&time=07:50")).await;
    assert_eq!(body["status"], "no_service", "{body}");
    assert_eq!(body["alternatives"], json!([]), "{body}");
    assert_eq!(body["changeLimit"], 0, "{body}");
}

/// What was searched: the booked ends, and the regular journey's options for
/// its owner's own session only, not for a group member, a follower of a share
/// link or the owner's connected app.
#[tokio::test]
#[ignore = "requires a live database: DATABASE_URL"]
async fn the_answer_says_what_was_searched() {
    use crate::data::journey_follows::{FollowThrough, follow_journey};
    use crate::routes::delegated_db_tests::{Auth, grant, harness, send, token as bearer_token};
    let pool = connect().await;
    let (_cleanup, token) = setup(&pool).await;
    let viewer = seed_user(&pool, VIEWER).await;
    let _now = crate::routes::pin_london_now_for_tests(london(day(DAY1), 6, 0));
    let router = router(pool.clone());
    let journey = save_journey(&router, &token).await;
    let query = format!("date={DAY2}");

    let (_, body) = repeat(&router, &token, journey, &query).await;
    assert_eq!(
        body["search"],
        json!({"origin": "ZTA", "destination": "ZTC", "planOptions": null}),
        "{body}"
    );

    let options = json!({"maxChanges": 1, "transit": "false", "avoidOperator": "GW"});
    regular_day(&pool, journey, &options, None).await;
    share(&pool, journey).await;
    // The last train is gone from the journey as it is now.
    exec(
        &pool,
        &format!(
            "DELETE FROM journey_legs WHERE journey_id = {journey} AND destination_crs = 'ZTC'"
        ),
    )
    .await;
    let (_, body) = repeat(&router, &token, journey, &query).await;
    assert_eq!(
        body["search"],
        json!({"origin": "ZTA", "destination": "ZTC", "planOptions": {"avoidOperator": "GW"}}),
        "{body}"
    );

    let ends = json!({"origin": "ZTA", "destination": "ZTC", "planOptions": null});
    let follower = seed_user(&pool, OTHER).await;
    let id = journey.to_string();
    let link = crate::data::unlisted_links::rotate_link(&pool, "journey", &id, USER, None)
        .await
        .expect("a share link");
    follow_journey(&pool, OTHER, journey, FollowThrough::Link(&link.token))
        .await
        .expect("followed");
    for other in [viewer, follower] {
        let (status, body) = repeat(&router, &other, journey, &query).await;
        assert_eq!((status, &body["search"]), (StatusCode::OK, &ends), "{body}");
    }
    let h = harness(pool.clone()).await;
    grant(&h, &token, &["journeys:read"]).await;
    let bearer = bearer_token(&h, USER, "journeys:read", 0);
    let uri = format!("/Journeys/{journey}/repeat?{query}");
    let reply = send(&h, "GET", &uri, &Auth::Bearer(&bearer), None, &[]).await;
    assert_eq!(reply.status, StatusCode::OK, "{}", reply.text);
    assert_eq!(reply.json()["search"], ends, "{}", reply.text);
}
