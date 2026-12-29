//! Timetabled untracked legs (DS-237) through the journey routes, against
//! a live database: a tram leg saved with its network and line is found in
//! the network's timetable on read (matched, retimed, not in the timetable,
//! no timetable for the date), its line's disruption shows, an edit that
//! keeps its stops keeps it timetabled, the save refuses a bad network or
//! line, and going back to an earlier plan restores its stops and line. An
//! itinerary saves with no train, and with a ride the timetable no longer has.
//!
//! The network is `ds_store::test_support::transit`'s hand-made one under a
//! test-only id: line `blue` from `9400ZZTTAAA` to `9400ZZTTBBB` (30
//! minutes; trams at 06:00, 07:00, 23:50 and 00:10, back at 07:30), service
//! on the fixture day and the day before.

use axum::body::Body;
use axum::http::{Request, StatusCode, header};
use chrono::{NaiveDate, TimeZone, Utc};
use ds_store::test_support::transit::{A, B, apply_situations, cleanup, seed, situation};
use serde_json::{Value, json};
use sqlx::PgPool;
use tower::ServiceExt;

use crate::auth::hash_session_token;
use crate::data::transit_planning::set_switch_for_tests;

const NETWORK: &str = "test-jtt";
const USER: &str = "TEST-TIMETABLED-LEGS";
const VIEWER: &str = "TEST-TIMETABLED-LEGS-VIEWER";
const STRANGER: &str = "TEST-TIMETABLED-LEGS-STRANGER";

/// A Wednesday in winter, so London time is UTC.
fn today() -> NaiveDate {
    NaiveDate::from_ymd_opt(2099, 11, 4).unwrap()
}

async fn connect() -> PgPool {
    let url = std::env::var("DATABASE_URL").expect("DATABASE_URL must be set to run this test");
    sqlx::postgres::PgPoolOptions::new()
        .max_connections(4)
        .connect(&url)
        .await
        .expect("connect to postgres")
}

async fn cleanup_user(pool: &PgPool) {
    cleanup_one(pool, USER).await;
}

async fn cleanup_one(pool: &PgPool, user: &str) {
    for sql in [
        "DELETE FROM journeys WHERE user_id = $1",
        "DELETE FROM journey_idempotency_keys WHERE user_id = $1",
        "DELETE FROM delegated_deletions WHERE user_id = $1",
        "DELETE FROM sessions WHERE user_id = $1",
        "DELETE FROM users WHERE id = $1",
    ] {
        sqlx::query(sql).bind(user).execute(pool).await.expect(sql);
    }
}

async fn session(pool: &PgPool) -> String {
    session_of(pool, USER).await
}

async fn session_of(pool: &PgPool, user: &str) -> String {
    sqlx::query("INSERT INTO users (id, name) VALUES ($1, $1) ON CONFLICT DO NOTHING")
        .bind(user)
        .execute(pool)
        .await
        .expect("seed user");
    let raw = format!("raw-timetabled-{user}");
    sqlx::query(
        "INSERT INTO sessions (id, user_id, expires_at) VALUES ($1, $2, now() + INTERVAL '1 day') \
         ON CONFLICT (id) DO UPDATE SET user_id = EXCLUDED.user_id, expires_at = EXCLUDED.expires_at",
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
        .merge(super::journeys::router())
        .with_state(crate::test_support::inert_app(pool))
}

async fn send(
    router: &axum::Router,
    method: &str,
    uri: &str,
    cookie: &str,
    body: Option<Value>,
) -> (StatusCode, Value) {
    let request = Request::builder()
        .method(method)
        .uri(uri)
        .header(header::COOKIE, format!("distant_signal_session={cookie}"));
    let request = match body {
        Some(body) => request
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(body.to_string())),
        None => request.body(Body::empty()),
    }
    .unwrap();
    let response = router.clone().oneshot(request).await.unwrap();
    let status = response.status();
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    (
        status,
        serde_json::from_slice(&bytes)
            .unwrap_or_else(|_| Value::String(String::from_utf8_lossy(&bytes).into_owned())),
    )
}

/// `HH:MM` on `date`, London (= UTC in November), RFC 3339.
fn at(date: NaiveDate, time: &str) -> String {
    format!("{date}T{time}:00Z")
}

/// A tram leg from Aaa to Bbb as a plan's transit leg is saved.
fn tram_leg(departure: &str, arrival: &str) -> Value {
    json!({
        "mode": "untracked",
        "transitMode": "tram",
        "lineName": "Blue Line",
        "originStopId": A,
        "destinationStopId": B,
        "plannedDeparture": departure,
        "plannedArrival": arrival,
        "transitNetwork": NETWORK,
        "transitLineId": "blue",
        "headsign": "Bbb",
    })
}

#[tokio::test]
#[ignore = "requires DATABASE_URL (a migrated database); --test-threads=1"]
#[expect(
    clippy::too_many_lines,
    reason = "test code: one scenario, read top to bottom"
)]
async fn a_timetabled_leg_is_found_in_its_timetable_on_every_read() {
    let _now = crate::routes::pin_london_now_for_tests(
        Utc.with_ymd_and_hms(2099, 11, 4, 5, 0, 0).unwrap(),
    );
    let _switch = set_switch_for_tests(&[NETWORK]);
    let pool = connect().await;
    cleanup_user(&pool).await;
    seed(&pool, NETWORK, today()).await;
    let cookie = session(&pool).await;
    let router = router(pool.clone());
    let day = today();

    // The 07:00 tram, as planned.
    let (status, created) = send(
        &router,
        "POST",
        "/Journeys",
        &cookie,
        Some(json!({ "leg": tram_leg(&at(day, "07:00"), &at(day, "07:30")) })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{created}");
    let journey_id = created["journeyId"].as_i64().unwrap();
    let hint: Value =
        sqlx::query_scalar("SELECT timetable_hint FROM journey_legs WHERE journey_id = $1")
            .bind(journey_id)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(
        hint,
        json!({ "tripId": "T0700", "feedVersion": "test-v1" }),
        "the ride matched at save time is kept as a hint"
    );

    // Moved four minutes, at midday (none near), and the day after the
    // feed's horizon.
    for (departure, arrival) in [
        (at(day, "07:04"), at(day, "07:34")),
        (at(day, "12:00"), at(day, "12:30")),
        (
            at(day.succ_opt().unwrap(), "07:00"),
            at(day.succ_opt().unwrap(), "07:30"),
        ),
    ] {
        let (status, added) = send(
            &router,
            "POST",
            &format!("/Journeys/{journey_id}/legs"),
            &cookie,
            Some(tram_leg(&departure, &arrival)),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{added}");
    }

    let (status, detail) = send(
        &router,
        "GET",
        &format!("/Journeys/{journey_id}"),
        &cookie,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{detail}");
    let legs = detail["legs"].as_array().unwrap();
    let matched = &legs[0];
    assert_eq!(matched["kind"], "untracked");
    assert_eq!(matched["transitNetwork"], NETWORK);
    assert_eq!(matched["transitLineId"], "blue");
    assert_eq!(matched["headsign"], "Bbb");
    let timetable = &matched["timetable"];
    assert_eq!(timetable["state"], "matched", "{timetable}");
    assert_eq!(timetable["network"], NETWORK);
    assert_eq!(timetable["line"]["id"], format!("{NETWORK}:blue"));
    assert_eq!(timetable["line"]["name"], "Blue Line");
    assert_eq!(timetable["line"]["colour"], "#1f6fb5");
    assert_eq!(timetable["line"]["mode"], "tram", "the network's mode");
    assert_eq!(timetable["scheduledDeparture"], "2099-11-04T07:00:00Z");
    assert_eq!(timetable["scheduledArrival"], "2099-11-04T07:30:00Z");
    assert_eq!(timetable["headsign"], "Bbb");
    assert_eq!(
        timetable["calls"],
        json!([
            {
                "stopId": A, "name": "Aaa", "platform": "To the city",
                "scheduledArrival": null, "scheduledDeparture": "2099-11-04T07:00:00Z",
            },
            {
                "stopId": B, "name": "Bbb", "platform": "To the city",
                "scheduledArrival": "2099-11-04T07:30:00Z", "scheduledDeparture": null,
            },
        ])
    );
    assert_eq!(timetable["notices"], json!([]));
    assert!(
        timetable.get("rides").is_none(),
        "the rides are for the server"
    );
    assert!(
        timetable.get("live").is_none() && timetable.get("expected").is_none(),
        "scheduled only"
    );

    assert_eq!(legs[1]["timetable"]["state"], "retimed");
    assert_eq!(
        legs[1]["timetable"]["scheduledDeparture"],
        "2099-11-04T07:00:00Z"
    );
    assert_eq!(legs[2]["timetable"]["state"], "notInTimetable");
    assert!(legs[2]["timetable"]["scheduledDeparture"].is_null());
    assert_eq!(legs[2]["timetable"]["calls"], json!([]));
    assert_eq!(legs[3]["timetable"]["state"], "noTimetable");
    assert_eq!(
        legs[3]["timetable"]["line"]["name"], "Blue Line",
        "the line is still known"
    );

    // A disruption on the line shows on every leg of it, with its page.
    apply_situations(
        &pool,
        NETWORK,
        vec![situation("SIT-1", "blue", "disrupted", None, Utc::now())],
        Utc::now(),
    )
    .await;
    let (_, detail) = send(
        &router,
        "GET",
        &format!("/Journeys/{journey_id}"),
        &cookie,
        None,
    )
    .await;
    let notices = &detail["legs"][0]["timetable"]["notices"];
    assert_eq!(notices[0]["kind"], "disruption", "{notices}");
    assert_eq!(notices[0]["lineId"], format!("{NETWORK}:blue"));
    assert_eq!(notices[0]["situationId"], "SIT-1");
    assert_eq!(
        notices[0]["message"],
        "Disruption reported on the Blue Line"
    );

    // An edit keeping the stops keeps it timetabled; one dropping them
    // doesn't.
    let leg_id = legs[1]["id"].as_i64().unwrap();
    let mut edit = tram_leg(&at(day, "07:00"), &at(day, "07:30"));
    for field in ["mode", "transitNetwork", "transitLineId", "headsign"] {
        edit.as_object_mut().unwrap().remove(field);
    }
    let (status, body) = send(
        &router,
        "PUT",
        &format!("/Journeys/{journey_id}/legs/{leg_id}"),
        &cookie,
        Some(edit.clone()),
    )
    .await;
    assert!(status.is_success(), "{status} {body}");
    let row: (Option<String>, Option<String>) =
        sqlx::query_as("SELECT transit_network, transit_line_id FROM journey_legs WHERE id = $1")
            .bind(leg_id)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(row, (Some(NETWORK.to_owned()), Some("blue".to_owned())));
    for field in ["originStopId", "destinationStopId"] {
        edit.as_object_mut().unwrap().remove(field);
    }
    let (status, body) = send(
        &router,
        "PUT",
        &format!("/Journeys/{journey_id}/legs/{leg_id}"),
        &cookie,
        Some(edit),
    )
    .await;
    assert!(status.is_success(), "{status} {body}");
    let row: (Option<String>, Option<String>) =
        sqlx::query_as("SELECT transit_network, headsign FROM journey_legs WHERE id = $1")
            .bind(leg_id)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(row, (None, None), "no stops, no timetable");

    cleanup_user(&pool).await;
    cleanup(&pool, NETWORK).await;
}

/// On the first day of a closure the day before's trams don't make it a day
/// the line runs, except for a ride after midnight, which is one of them;
/// the other way round on the first day it runs again (DS-1215). Nor do they
/// when they are near the planned time: the last tram or the end of a night
/// service before the closure, or the first tram after it.
#[tokio::test]
#[ignore = "requires DATABASE_URL (a migrated database); --test-threads=1"]
async fn a_closed_day_next_to_a_running_one_has_no_service() {
    let day = today();
    let day_before = day.pred_opt().unwrap();
    let _now = crate::routes::pin_london_now_for_tests(
        Utc.with_ymd_and_hms(2099, 11, 3, 5, 0, 0).unwrap(),
    );
    let _switch = set_switch_for_tests(&[NETWORK]);
    let pool = connect().await;
    let owner = ds_store::test_support::schedule_fixture_pool(&pool).await;
    let near = "notInTimetable";
    let none = "noService";
    // The closed day, a trip moved to another time (minutes after midnight),
    // and each ride planned on `day` with its state.
    let cases = [
        (
            day,
            None,
            vec![("00:30", near), ("07:00", none), ("12:00", none)],
        ),
        (
            day_before,
            None,
            vec![("00:30", none), ("07:00", "matched"), ("12:00", near)],
        ),
        (day, Some(("T2450", 25 * 60 + 10)), vec![("05:00", none)]),
        (day, Some(("T2450", 29 * 60 + 10)), vec![("08:30", none)]),
        (
            day_before,
            Some(("T0600", 5 * 60 + 20)),
            vec![("01:30", none)],
        ),
    ];
    let (mut found, mut expected) = (Vec::new(), Vec::new());
    for (closed, moved, rides) in cases {
        cleanup_user(&pool).await;
        cleanup(&pool, NETWORK).await;
        seed(&pool, NETWORK, day).await;
        sqlx::query("DELETE FROM transit_service_days WHERE network = $1 AND service_date = $2")
            .bind(NETWORK)
            .bind(closed)
            .execute(&pool)
            .await
            .unwrap();
        if let Some((trip, minutes)) = moved {
            sqlx::query(
                "UPDATE transit_trips SET start_s = $3 WHERE network = $1 AND trip_id = $2",
            )
            .bind(NETWORK)
            .bind(trip)
            .bind(minutes * 60)
            .execute(&owner)
            .await
            .unwrap();
        }
        let cookie = session(&pool).await;
        let router = router(pool.clone());
        for (departure, state) in rides {
            let planned: chrono::DateTime<Utc> = at(day, departure).parse().unwrap();
            let arrival = (planned + chrono::Duration::minutes(30)).to_rfc3339();
            let (status, created) = send(
                &router,
                "POST",
                "/Journeys",
                &cookie,
                Some(json!({ "leg": tram_leg(&at(day, departure), &arrival) })),
            )
            .await;
            assert_eq!(status, StatusCode::OK, "{created}");
            let uri = format!("/Journeys/{}", created["journeyId"]);
            let (_, detail) = send(&router, "GET", &uri, &cookie, None).await;
            let label = format!("{closed} closed, {moved:?}, {departure}");
            found.push((
                label.clone(),
                detail["legs"][0]["timetable"]["state"].clone(),
            ));
            expected.push((label, json!(state)));
        }
    }
    cleanup_user(&pool).await;
    cleanup(&pool, NETWORK).await;
    assert_eq!(found, expected);
}

#[tokio::test]
#[ignore = "requires DATABASE_URL (a migrated database); --test-threads=1"]
async fn a_bad_network_or_line_is_refused_with_a_sentence() {
    let _now = crate::routes::pin_london_now_for_tests(
        Utc.with_ymd_and_hms(2099, 11, 4, 5, 0, 0).unwrap(),
    );
    let _switch = set_switch_for_tests(&[NETWORK]);
    let pool = connect().await;
    cleanup_user(&pool).await;
    seed(&pool, NETWORK, today()).await;
    let cookie = session(&pool).await;
    let router = router(pool.clone());
    let day = today();
    let leg = || tram_leg(&at(day, "07:00"), &at(day, "07:30"));
    let with = |field: &str, value: Value| {
        let mut leg = leg();
        leg[field] = value;
        leg
    };
    let without = |field: &str| {
        let mut leg = leg();
        leg.as_object_mut().unwrap().remove(field);
        leg
    };
    for (body, expected) in [
        (
            with("transitNetwork", json!("nowhere")),
            "transitNetwork nowhere is not a network we plan with.",
        ),
        (
            with("transitLineId", json!("purple")),
            "transitLineId purple is not a line of test-jtt.",
        ),
        (
            without("transitLineId"),
            "A leg with a transitNetwork needs its transitLineId, such as victoria.",
        ),
        (
            without("transitNetwork"),
            "transitLineId and headsign need a transitNetwork.",
        ),
        (
            with("transitMode", json!("bus")),
            "Only a tube, dlr, tram leg can have a transitNetwork.",
        ),
    ] {
        let (status, answer) = send(
            &router,
            "POST",
            "/Journeys",
            &cookie,
            Some(json!({ "leg": body })),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{answer}");
        assert_eq!(answer, Value::String(expected.to_owned()));
    }
    // A train leg of an itinerary takes none of it.
    let (status, answer) = send(
        &router,
        "POST",
        "/Journeys/itinerary",
        &cookie,
        Some(json!({
            "legs": [{
                "trainUid": "A00001", "serviceDate": day.to_string(),
                "transitNetwork": NETWORK,
            }]
        })),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{answer}");
    cleanup_user(&pool).await;
    cleanup(&pool, NETWORK).await;
}

/// Going back to an earlier plan restores an untracked leg's stops and
/// network ride (it dropped them before DS-237).
#[tokio::test]
#[ignore = "requires DATABASE_URL (a migrated database); --test-threads=1"]
async fn going_back_to_an_earlier_plan_keeps_its_stops_and_line() {
    // Under way (a change before the journey starts only updates the
    // booked plan): on the 07:00 tram.
    let _now = crate::routes::pin_london_now_for_tests(
        Utc.with_ymd_and_hms(2099, 11, 4, 7, 5, 0).unwrap(),
    );
    let _switch = set_switch_for_tests(&[NETWORK]);
    let pool = connect().await;
    cleanup_user(&pool).await;
    seed(&pool, NETWORK, today()).await;
    let cookie = session(&pool).await;
    let router = router(pool.clone());
    let day = today();

    let (status, created) = send(
        &router,
        "POST",
        "/Journeys",
        &cookie,
        Some(json!({ "leg": tram_leg(&at(day, "07:00"), &at(day, "07:30")) })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{created}");
    let journey_id = created["journeyId"].as_i64().unwrap();
    let leg_id = created["legId"].as_i64().unwrap();
    // Swapped for a walk, by the traveller's choice.
    let (status, replaced) = send(
        &router,
        "POST",
        &format!("/Journeys/{journey_id}/legs/{leg_id}/replace"),
        &cookie,
        Some(json!({
            "cause": "choice",
            "legs": [{
                "kind": "untracked", "transitMode": "walk",
                "plannedDeparture": at(day, "07:00"), "plannedArrival": at(day, "07:40"),
            }],
        })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{replaced}");
    let (status, history) = send(
        &router,
        "GET",
        &format!("/Journeys/{journey_id}/revisions"),
        &cookie,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{history}");
    let first = history["revisions"]
        .as_array()
        .unwrap()
        .iter()
        .find(|r| r["revisionNo"] == 1)
        .unwrap()
        .clone();
    assert_eq!(first["legs"][0]["originStopId"], A, "{first}");
    assert_eq!(first["legs"][0]["transitLineId"], "blue");
    let (status, undone) = send(
        &router,
        "POST",
        &format!("/Journeys/{journey_id}/revisions/1/revert"),
        &cookie,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{undone}");
    let (_, detail) = send(
        &router,
        "GET",
        &format!("/Journeys/{journey_id}"),
        &cookie,
        None,
    )
    .await;
    let leg = &detail["legs"][0];
    assert_eq!(leg["transitMode"], "tram", "{detail}");
    assert_eq!(leg["originStopId"], A);
    assert_eq!(leg["destinationStopId"], B);
    assert_eq!(leg["transitNetwork"], NETWORK);
    assert_eq!(leg["headsign"], "Bbb");
    assert_eq!(leg["timetable"]["state"], "matched");
    cleanup_user(&pool).await;
    cleanup(&pool, NETWORK).await;
}

/// On a network whose stations are `TfL`'s stops (phase C), a timetabled
/// leg says which of its boarding stop's live predictions are its line's
/// and reach its alighting stop: the line, and the last stations of its
/// rides. Elsewhere it says nothing.
#[tokio::test]
#[ignore = "requires DATABASE_URL (a migrated database); --test-threads=1"]
async fn a_tfl_leg_names_the_live_arrivals_that_reach_its_stop() {
    const TFL_NETWORK: &str = "test-tfl-arrivals";
    let _now = crate::routes::pin_london_now_for_tests(
        Utc.with_ymd_and_hms(2099, 11, 4, 5, 0, 0).unwrap(),
    );
    let _switch = set_switch_for_tests(&[TFL_NETWORK, NETWORK]);
    let pool = connect().await;
    cleanup_user(&pool).await;
    seed(&pool, TFL_NETWORK, today()).await;
    seed(&pool, NETWORK, today()).await;
    let cookie = session(&pool).await;
    let router = router(pool.clone());
    let day = today();
    let mut tfl_leg = tram_leg(&at(day, "07:00"), &at(day, "07:30"));
    tfl_leg["transitNetwork"] = json!(TFL_NETWORK);
    let (status, created) = send(
        &router,
        "POST",
        "/Journeys",
        &cookie,
        Some(json!({ "leg": tfl_leg })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{created}");
    let journey_id = created["journeyId"].as_i64().unwrap();
    let (status, added) = send(
        &router,
        "POST",
        &format!("/Journeys/{journey_id}/legs"),
        &cookie,
        Some(tram_leg(&at(day, "07:00"), &at(day, "07:30"))),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{added}");
    let (_, detail) = send(
        &router,
        "GET",
        &format!("/Journeys/{journey_id}"),
        &cookie,
        None,
    )
    .await;
    assert_eq!(
        detail["legs"][0]["timetable"]["liveArrivals"],
        json!({
            "stopId": "940GZZTTAAA",
            "lineId": "blue",
            "destinations": ["Bbb"],
        }),
        "{detail}"
    );
    assert_eq!(
        detail["legs"][0]["timetable"]["calls"][0]["stopId"], "940GZZTTAAA",
        "TfL's spelling"
    );
    assert!(
        detail["legs"][1]["timetable"].get("liveArrivals").is_none(),
        "no live arrivals off TfL: {detail}"
    );
    cleanup_user(&pool).await;
    cleanup(&pool, TFL_NETWORK).await;
    cleanup(&pool, NETWORK).await;
}

/// `USER`'s journey of a walk, the 07:00 tram and a walk, as a plan with no
/// train is saved.
fn rides_only(day: NaiveDate) -> Value {
    let mut ride = tram_leg(&at(day, "07:00"), &at(day, "07:30"));
    ride.as_object_mut().unwrap().remove("mode");
    ride["kind"] = json!("untracked");
    ride["originName"] = json!("Aaa");
    ride["destinationName"] = json!("Bbb");
    let walk = |from: &str, to: &str, departure: &str, arrival: &str| {
        json!({
            "kind": "untracked", "transitMode": "walk", "originName": from,
            "destinationName": to, "plannedDeparture": at(day, departure),
            "plannedArrival": at(day, arrival),
        })
    };
    json!({ "customName": "By tram", "legs": [
        walk("Home", "Aaa", "06:50", "06:58"),
        ride,
        walk("Bbb", "Work", "07:30", "07:40"),
    ]})
}

async fn save(
    router: &axum::Router,
    cookie: &str,
    key: Option<&str>,
    body: &Value,
) -> (StatusCode, Value) {
    let mut request = Request::builder()
        .method("POST")
        .uri("/Journeys/itinerary")
        .header(header::COOKIE, format!("distant_signal_session={cookie}"))
        .header(header::CONTENT_TYPE, "application/json");
    if let Some(key) = key {
        request = request.header("idempotency-key", key);
    }
    let request = request.body(Body::from(body.to_string())).unwrap();
    let response = router.clone().oneshot(request).await.unwrap();
    let status = response.status();
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    (
        status,
        serde_json::from_slice(&bytes)
            .unwrap_or_else(|_| Value::String(String::from_utf8_lossy(&bytes).into_owned())),
    )
}

/// The network, line and stops saved for the journey's legs that have a
/// stop or a network, in order.
async fn saved_rides(
    pool: &PgPool,
    journey_id: i64,
) -> Vec<(
    Option<String>,
    Option<String>,
    Option<String>,
    Option<String>,
)> {
    sqlx::query_as(
        "SELECT transit_network, transit_line_id, origin_stop_id, destination_stop_id \
         FROM journey_legs WHERE journey_id = $1 AND transit_mode = 'tram' ORDER BY leg_order",
    )
    .bind(journey_id)
    .fetch_all(pool)
    .await
    .unwrap()
}

/// A journey with no train saves in one request and works everywhere a
/// journey does: its page, the lists, a group, its calendar event, the
/// alternatives, and taking its legs away one by one.
#[tokio::test]
#[ignore = "requires DATABASE_URL (a migrated database); --test-threads=1"]
#[expect(
    clippy::too_many_lines,
    reason = "test code: one scenario, read top to bottom"
)]
async fn an_itinerary_with_no_train_is_a_journey_everywhere() {
    const GROUP: &str = "TEST-TIMETABLED-LEGS-GROUP";
    let _now = crate::routes::pin_london_now_for_tests(
        Utc.with_ymd_and_hms(2099, 11, 4, 5, 0, 0).unwrap(),
    );
    let _switch = set_switch_for_tests(&[NETWORK]);
    let pool = connect().await;
    let drop_group = || async {
        sqlx::query("DELETE FROM groups WHERE id = $1")
            .bind(GROUP)
            .execute(&pool)
            .await
            .unwrap();
        for user in [VIEWER, STRANGER] {
            cleanup_one(&pool, user).await;
        }
    };
    drop_group().await;
    cleanup_user(&pool).await;
    seed(&pool, NETWORK, today()).await;
    let cookie = session(&pool).await;
    let viewer = session_of(&pool, VIEWER).await;
    let stranger = session_of(&pool, STRANGER).await;
    let router = router(pool.clone());
    let day = today();

    let (status, saved) = save(&router, &cookie, None, &rides_only(day)).await;
    assert_eq!(status, StatusCode::OK, "{saved}");
    assert!(saved["trackingId"].is_null(), "{saved}");
    assert!(saved["trackingPublicId"].is_null(), "{saved}");
    assert_eq!(saved["legId"], saved["legs"][0]["legId"]);
    for leg in saved["legs"].as_array().unwrap() {
        assert_eq!(leg["kind"], "untracked");
        assert!(leg["trackingId"].is_null());
        assert!(leg.get("timetableNotSaved").is_none(), "{leg}");
    }
    let journey_id = saved["journeyId"].as_i64().unwrap();
    let page = format!("/Journeys/{journey_id}");

    let (status, detail) = send(&router, "GET", &page, &cookie, None).await;
    assert_eq!(status, StatusCode::OK, "{detail}");
    assert_eq!(detail["legs"].as_array().unwrap().len(), 3);
    assert_eq!(detail["legs"][1]["timetable"]["state"], "matched");
    assert!(detail["legs"][1]["delayRepay"].is_null(), "{detail}");

    // Nobody else reads it until it is shared with a group they are in.
    for (who, cookie) in [("viewer", &viewer), ("stranger", &stranger)] {
        let (status, _) = send(&router, "GET", &page, cookie, None).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{who}");
    }
    sqlx::query("INSERT INTO groups (id, name, created_by) VALUES ($1, 'Trams', $2)")
        .bind(GROUP)
        .bind(USER)
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query(
        "INSERT INTO group_members (group_id, user_id, role) \
         VALUES ($1, $2, 'owner'), ($1, $3, 'member')",
    )
    .bind(GROUP)
    .bind(USER)
    .bind(VIEWER)
    .execute(&pool)
    .await
    .unwrap();
    assert!(
        crate::data::groups::add_journey_to_group(&pool, GROUP, journey_id, USER)
            .await
            .unwrap()
    );
    let (status, shared) = send(&router, "GET", &page, &viewer, None).await;
    assert_eq!(status, StatusCode::OK, "{shared}");
    assert_eq!(shared["isOwner"], false);
    let (status, _) = send(&router, "GET", &page, &stranger, None).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let row = crate::data::groups::list_group_journeys(&pool, GROUP)
        .await
        .unwrap()
        .pop()
        .expect("the group lists it");
    assert_eq!(row.leg_count, 3);
    assert_eq!(row.kind, "untracked");
    assert!(row.planned_departure.is_some());

    // The owner's list, and the calendar event with the last leg's end.
    let row = || async {
        crate::data::journeys::list_journeys_for_user(
            &pool,
            USER,
            crate::data::journeys::ListInclude::OWN,
        )
        .await
        .unwrap()
        .pop()
        .expect("the list has it")
    };
    let listed = row().await;
    assert_eq!((listed.leg_count, listed.train_leg_count), (3, 0));
    assert!(!listed.travelled);
    let facts = crate::data::calendar_feed::JourneyFacts::from(&listed);
    assert_eq!(
        facts.planned_end,
        Some(Utc.with_ymd_and_hms(2099, 11, 4, 7, 40, 0).unwrap())
    );
    assert!(!facts.has_train_leg);

    // There is no train to find another for.
    let ride = saved["legs"][1]["legId"].as_i64().unwrap();
    let (status, answer) = send(
        &router,
        "GET",
        &format!("{page}/legs/{ride}/alternatives?cause=choice"),
        &cookie,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{answer}");

    // Over once its last leg has arrived.
    sqlx::query(
        "UPDATE journey_legs SET planned_departure = planned_departure - INTERVAL '90 years', \
                planned_arrival = planned_arrival - INTERVAL '90 years' WHERE journey_id = $1",
    )
    .bind(journey_id)
    .execute(&pool)
    .await
    .unwrap();
    let listed = row().await;
    assert!(listed.travelled);
    assert_eq!(listed.finished_leg_count, 3);

    // Only the owner takes legs away; the last one takes the journey.
    let legs: Vec<i64> = saved["legs"]
        .as_array()
        .unwrap()
        .iter()
        .map(|leg| leg["legId"].as_i64().unwrap())
        .collect();
    let (status, _) = send(
        &router,
        "DELETE",
        &format!("{page}/legs/{}", legs[1]),
        &viewer,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    for leg in [legs[1], legs[0], legs[2]] {
        let (status, _) = send(&router, "GET", &page, &cookie, None).await;
        assert_eq!(status, StatusCode::OK, "before leg {leg} goes");
        let (status, answer) = send(
            &router,
            "DELETE",
            &format!("{page}/legs/{leg}"),
            &cookie,
            None,
        )
        .await;
        assert_eq!(status, StatusCode::NO_CONTENT, "{answer}");
    }
    let (status, _) = send(&router, "GET", &page, &cookie, None).await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    drop_group().await;
    cleanup_user(&pool).await;
    cleanup(&pool, NETWORK).await;
}

/// A ride the timetable no longer has is saved without its link and the
/// answer says why; a malformed one is refused and leaves the key unused;
/// a retry gets the first answer even when the timetable is back.
#[tokio::test]
#[ignore = "requires DATABASE_URL (a migrated database); --test-threads=1"]
#[expect(
    clippy::too_many_lines,
    reason = "test code: one scenario, read top to bottom"
)]
async fn a_ride_not_in_the_timetable_is_saved_without_its_link() {
    let _now = crate::routes::pin_london_now_for_tests(
        Utc.with_ymd_and_hms(2099, 11, 4, 5, 0, 0).unwrap(),
    );
    let switch = set_switch_for_tests(&[NETWORK]);
    let pool = connect().await;
    cleanup_user(&pool).await;
    seed(&pool, NETWORK, today()).await;
    let cookie = session(&pool).await;
    let router = router(pool.clone());
    let day = today();
    let with = |field: &str, value: Value| {
        let mut body = rides_only(day);
        body["legs"][1][field] = value;
        body
    };
    let some = |value: &str| Some(value.to_owned());
    // A ride as it is sent by a client that knows nothing of networks.
    let no_network = |origin: Value| {
        let mut body = with("originStopId", origin);
        let ride = body["legs"][1].as_object_mut().unwrap();
        for field in ["transitNetwork", "transitLineId", "headsign"] {
            ride.remove(field);
        }
        body
    };
    let both_unknown = || {
        let mut body = with("transitLineId", json!("purple"));
        body["legs"][1]["destinationStopId"] = json!("9400ZZTTZZZ");
        body
    };

    for (body, why, stops) in [
        (
            with("transitLineId", json!("purple")),
            "line_unknown",
            (some(A), some(B)),
        ),
        (
            with("transitNetwork", json!("nowhere")),
            "network_unavailable",
            (some(A), some(B)),
        ),
        (
            with("transitNetwork", json!("test-no-feed")),
            "network_unavailable",
            (some(A), some(B)),
        ),
        (
            with("destinationStopId", json!("9400ZZTTZZZ")),
            "stop_unknown",
            (some(A), None),
        ),
        (
            with("originStopId", json!("9400ZZTTZZZ")),
            "stop_unknown",
            (None, some(B)),
        ),
        (
            no_network(json!("9400ZZTTZZZ")),
            "stop_unknown",
            (None, some(B)),
        ),
        // The line is unknown too: only the stop is given.
        (both_unknown(), "stop_unknown", (some(A), None)),
    ] {
        let (status, saved) = save(&router, &cookie, None, &body).await;
        assert_eq!(status, StatusCode::OK, "{why}: {saved}");
        assert_eq!(saved["legs"][1]["timetableNotSaved"], why, "{saved}");
        assert!(saved["legs"][0].get("timetableNotSaved").is_none());
        let (_, detail) = send(
            &router,
            "GET",
            &format!("/Journeys/{}", saved["journeyId"]),
            &cookie,
            None,
        )
        .await;
        for field in ["originName", "destinationName"] {
            assert_eq!(detail["legs"][1][field], body["legs"][1][field], "{detail}");
        }
        assert_eq!(
            saved_rides(&pool, saved["journeyId"].as_i64().unwrap()).await,
            [(None, None, stops.0, stops.1)],
            "{why}"
        );
    }

    // Malformed is still a 400, and the key can be used again.
    for (field, value) in [
        ("transitLineId", json!(format!("{NETWORK}:blue"))),
        ("transitLineId", Value::Null),
        ("transitNetwork", json!("Not A Network")),
        ("headsign", json!("x".repeat(101))),
        ("originStopId", json!("not a stop")),
        ("transitMode", json!("bus")),
    ] {
        let (status, answer) = save(&router, &cookie, Some("ride"), &with(field, value)).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{field}: {answer}");
    }

    for end in ["origin", "destination"] {
        let mut nameless = with(&format!("{end}StopId"), json!("9400ZZTTZZZ"));
        nameless["legs"][1][format!("{end}Name")] = Value::Null;
        let (status, answer) = save(&router, &cookie, Some("ride"), &nameless).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{answer}");
        assert!(
            answer
                .as_str()
                .unwrap()
                .contains(&format!("needs its {end}Name")),
            "{answer}"
        );
    }

    // A `metro` leg has no timetable to lose, so its unknown stop is refused.
    let mut metro = rides_only(day);
    metro["legs"].as_array_mut().unwrap().push(json!({
        "kind": "untracked", "transitMode": "metro", "originName": "Work",
        "destinationName": "Shops", "originStopId": "940GZZNOWHERE",
        "plannedDeparture": at(day, "07:40"), "plannedArrival": at(day, "07:50"),
    }));
    let (status, answer) = save(&router, &cookie, Some("ride"), &metro).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{answer}");
    assert!(
        answer
            .as_str()
            .unwrap()
            .contains("originStopId 940GZZNOWHERE is not a stop we know."),
        "{answer}"
    );

    // The network is off: its tram stops are unknown too.
    drop(switch);
    let switch = set_switch_for_tests(&[]);
    let (status, saved) = save(&router, &cookie, Some("ride"), &rides_only(day)).await;
    assert_eq!(status, StatusCode::OK, "{saved}");
    assert_eq!(saved["legs"][1]["timetableNotSaved"], "stop_unknown");
    assert_eq!(
        saved_rides(&pool, saved["journeyId"].as_i64().unwrap()).await,
        [(None, None, None, None)]
    );
    drop(switch);

    // Back on, the same key gives the first answer; a new one links it.
    let _switch = set_switch_for_tests(&[NETWORK]);
    let (status, again) = save(&router, &cookie, Some("ride"), &rides_only(day)).await;
    assert_eq!((status, &again), (StatusCode::OK, &saved));
    let (status, linked) = save(&router, &cookie, Some("ride-2"), &rides_only(day)).await;
    assert_eq!(status, StatusCode::OK, "{linked}");
    assert!(linked["legs"][1].get("timetableNotSaved").is_none());
    let journey_id = linked["journeyId"].as_i64().unwrap();
    assert_eq!(
        saved_rides(&pool, journey_id).await,
        [(some(NETWORK), some("blue"), some(A), some(B))]
    );

    // Replacing a leg says nothing about a link, so it still refuses.
    let leg = linked["legs"][1]["legId"].as_i64().unwrap();
    let (status, answer) = send(
        &router,
        "POST",
        &format!("/Journeys/{journey_id}/legs/{leg}/replace"),
        &cookie,
        Some(json!({
            "cause": "choice",
            "legs": [with("transitLineId", json!("purple"))["legs"][1]],
        })),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{answer}");

    cleanup_user(&pool).await;
    cleanup(&pool, NETWORK).await;
}

/// The parts of a journey with no train that its page doesn't show: its
/// operator filter, when to leave, the account export and "Save again".
#[tokio::test]
#[ignore = "requires DATABASE_URL (a migrated database); --test-threads=1"]
async fn a_journey_with_no_train_has_a_filter_a_leave_by_an_export_and_a_way_back() {
    crate::data::recently_deleted::set_for_tests(true, 7);
    let _now = crate::routes::pin_london_now_for_tests(
        Utc.with_ymd_and_hms(2099, 11, 4, 5, 0, 0).unwrap(),
    );
    let _switch = set_switch_for_tests(&[NETWORK]);
    let pool = connect().await;
    cleanup_user(&pool).await;
    seed(&pool, NETWORK, today()).await;
    let cookie = session(&pool).await;
    let router = router(pool.clone());

    // An operator known only from the timetable of the rides' day.
    let owner = ds_store::test_support::schedule_fixture_pool(&pool).await;
    let unseed = "DELETE FROM schedule_services WHERE uid = 'TESTJTT'";
    sqlx::query(unseed).execute(&owner).await.unwrap();
    sqlx::query(
        "INSERT INTO schedule_services (service_date, uid, mode, stp, operator_atoc) \
         VALUES ($1, 'TESTJTT', 'train', 'P', 'Z8')",
    )
    .bind(today())
    .execute(&owner)
    .await
    .unwrap();
    let mut body = rides_only(today());
    body["operatorFilter"] = json!({"mode": "only", "entries": ["Z9"]});
    let (status, answer) = save(&router, &cookie, None, &body).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{answer}");
    body["operatorFilter"] = json!({"mode": "only", "entries": ["Z8"]});
    let (status, saved) = save(&router, &cookie, None, &body).await;
    assert_eq!(status, StatusCode::OK, "{saved}");
    let journey_id = saved["journeyId"].as_i64().unwrap();
    let page = format!("/Journeys/{journey_id}");
    let (_, detail) = send(&router, "GET", &page, &cookie, None).await;
    assert_eq!(detail["operatorFilter"]["mode"], "only", "{detail}");

    let (status, leave) = send(
        &router,
        "PUT",
        &format!("{page}/station-buffer"),
        &cookie,
        Some(json!({ "minutes": 10 })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{leave}");
    let time = |value: &Value| value.as_str().unwrap().parse::<chrono::DateTime<Utc>>();
    assert_eq!(
        time(&leave["leaveBy"]["at"]).unwrap(),
        Utc.with_ymd_and_hms(2099, 11, 4, 6, 40, 0).unwrap(),
        "{leave}"
    );

    let export = crate::data::account::export_account(&pool, USER)
        .await
        .expect("export")
        .expect("the user exists");
    let export = serde_json::to_value(&export).unwrap();
    let legs = export["journeys"][0]["legs"].as_array().unwrap();
    assert_eq!(legs.len(), 3, "{export}");
    assert_eq!(legs[1]["origin_stop_id"], A, "{export}");

    let (status, answer) = send(&router, "DELETE", &page, &cookie, None).await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{answer}");
    let deletion: i64 = sqlx::query_scalar("SELECT id FROM delegated_deletions WHERE user_id = $1")
        .bind(USER)
        .fetch_one(&pool)
        .await
        .unwrap();
    let (status, restored) = send(
        &router,
        "POST",
        &format!("/Journeys/recently-deleted/{deletion}/restore"),
        &cookie,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{restored}");
    let outcomes: Vec<_> = restored["legs"]
        .as_array()
        .unwrap()
        .iter()
        .map(|leg| leg["outcome"].as_str().unwrap())
        .collect();
    assert_eq!(outcomes, ["untracked"; 3], "{restored}");
    let rides = saved_rides(&pool, restored["journeyId"].as_i64().unwrap()).await;
    assert_eq!(rides.len(), 1);
    assert_eq!(rides[0].2.as_deref(), Some(A), "its stops are back");
    sqlx::query(unseed).execute(&owner).await.unwrap();

    cleanup_user(&pool).await;
    cleanup(&pool, NETWORK).await;
}
