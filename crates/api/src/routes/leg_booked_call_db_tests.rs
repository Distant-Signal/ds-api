//! The calls picked on a leg whose train calls twice at a station
//! (`data::booked_call`), through the journey routes, against a live
//! database.
//!
//! Fixtures: synthetic UIDs (`ZBK00n`), TIPLOCs (`ZBKT.`) and CRS codes
//! (`ZB.`) that no real train or station has.

use chrono::{DateTime, NaiveDate, NaiveTime, Utc};
use serde_json::{Value, json};
use sqlx::PgPool;

use super::leg_arrival_db_tests::{USER, cleanup, connect, read_detail, router, session};
use crate::test_support::FixtureCleanup;

const LOOP: &str = "ZBK001";
/// The same calls an hour and a quarter later.
const LATER: &str = "ZBK002";
/// Runs through the hour that repeats on 25 October 2026.
const NIGHT: &str = "ZBK003";

type Times = (&'static str, Option<&'static str>, Option<&'static str>);

const LOOP_CALLS: [Times; 5] = [
    ("A", None, Some("09:00")),
    ("B", Some("09:30"), Some("09:31")),
    ("C", Some("09:45"), Some("09:46")),
    ("B", Some("10:00"), Some("10:01")),
    ("D", Some("10:30"), None),
];
const LATER_CALLS: [Times; 5] = [
    ("A", None, Some("10:15")),
    ("B", Some("10:45"), Some("10:46")),
    ("C", Some("11:00"), Some("11:01")),
    ("B", Some("11:15"), Some("11:16")),
    ("D", Some("11:45"), None),
];
const NIGHT_CALLS: [Times; 4] = [
    ("A", None, Some("00:40")),
    ("B", Some("01:49"), Some("01:50")),
    ("C", Some("01:10"), Some("01:11")),
    ("D", Some("02:05"), None),
];

fn date() -> NaiveDate {
    crate::routes::london_today() + chrono::Duration::days(2)
}

fn night() -> NaiveDate {
    "2026-10-25".parse().unwrap()
}

/// `time` on the London clock on [`date`].
fn at(time: &str) -> DateTime<Utc> {
    let time = NaiveTime::parse_from_str(time, "%H:%M").unwrap();
    crate::data::eta_blend::london_to_utc(date().and_time(time)).unwrap()
}

async fn seed(pool: &PgPool) -> FixtureCleanup {
    let seed = ds_store::test_support::schedule_fixture_pool(pool).await;
    let guard = FixtureCleanup::new(
        &seed,
        vec![
            "DELETE FROM schedule_calling_points_full WHERE uid LIKE 'ZBK00%'".to_string(),
            "DELETE FROM tiploc_crs WHERE tiploc LIKE 'ZBKT%'".to_string(),
            "DELETE FROM trains WHERE train_uid LIKE 'ZBK00%'".to_string(),
        ],
    )
    .await;
    for letter in ["A", "B", "C", "D"] {
        sqlx::query(
            "INSERT INTO tiploc_crs (tiploc, crs, station_name, stanox, source_sequence) \
             VALUES ('ZBKT' || $1, 'ZB' || $1, 'Booked ' || $1, '99998', 1)",
        )
        .bind(letter)
        .execute(&seed)
        .await
        .expect("seed tiploc_crs");
    }
    let trains: [(&str, NaiveDate, &[Times]); 3] = [
        (LOOP, date(), &LOOP_CALLS),
        (LATER, date(), &LATER_CALLS),
        (NIGHT, night(), &NIGHT_CALLS),
    ];
    for (uid, date, calls) in trains {
        for (seq, (letter, arrival, departure)) in calls.iter().enumerate() {
            let kind = match (arrival, departure) {
                (None, _) => "origin",
                (_, None) => "terminate",
                _ => "intermediate",
            };
            sqlx::query(
                "INSERT INTO schedule_calling_points_full \
                     (service_date, uid, seq, tiploc, kind, booked_arrival, booked_departure, \
                      public_arrival, public_departure, day_offset, can_board, can_alight) \
                 VALUES ($1, $2, $3, 'ZBKT' || $4, $5, $6::time, $7::time, $6::time, $7::time, \
                         0, $7 IS NOT NULL, $6 IS NOT NULL)",
            )
            .bind(date)
            .bind(uid)
            .bind(i16::try_from(seq).unwrap())
            .bind(letter)
            .bind(kind)
            .bind(arrival)
            .bind(departure)
            .execute(&seed)
            .await
            .expect("seed calling point");
        }
    }
    guard
}

async fn post(pool: &PgPool, uri: &str, cookie: &str, body: &Value) -> (u16, Value) {
    post_keyed(pool, uri, cookie, body, None).await
}

/// [`post`] with an `Idempotency-Key`.
async fn post_keyed(
    pool: &PgPool,
    uri: &str,
    cookie: &str,
    body: &Value,
    key: Option<&str>,
) -> (u16, Value) {
    use axum::http::{Request, header};
    use tower::ServiceExt;
    let mut request = Request::post(uri)
        .header(header::CONTENT_TYPE, "application/json")
        .header(header::COOKIE, format!("distant_signal_session={cookie}"));
    if let Some(key) = key {
        request = request.header("Idempotency-Key", key);
    }
    let request = request
        .body(axum::body::Body::from(body.to_string()))
        .unwrap();
    let response = router(pool.clone()).oneshot(request).await.unwrap();
    let status = response.status().as_u16();
    let bytes = axum::body::to_bytes(response.into_body(), 1 << 20)
        .await
        .unwrap();
    let value = serde_json::from_slice(&bytes)
        .unwrap_or_else(|_| Value::String(String::from_utf8_lossy(&bytes).into_owned()));
    (status, value)
}

type Stored = (Option<DateTime<Utc>>, Option<DateTime<Utc>>);

async fn stored(pool: &PgPool, leg: i64) -> Stored {
    sqlx::query_as("SELECT booked_departure, booked_arrival FROM journey_legs WHERE id = $1")
        .bind(leg)
        .fetch_one(pool)
        .await
        .expect("the leg")
}

/// What the journey's one plan has booked for the leg.
async fn planned(pool: &PgPool, leg: i64) -> Stored {
    sqlx::query_as(
        "SELECT booked_departure, booked_arrival FROM journey_revision_legs \
         WHERE source_leg_id = $1",
    )
    .bind(leg)
    .fetch_one(pool)
    .await
    .expect("one booked plan")
}

/// A journey with one window leg ZBB to ZBD, with no train yet:
/// `(journey, leg)`.
async fn window_journey(pool: &PgPool, cookie: &str) -> (i64, i64) {
    let (status, created) = post(
        pool,
        "/Journeys",
        cookie,
        &json!({ "leg": {
            "mode": "window", "originCrs": "ZBB", "destinationCrs": "ZBD",
            "serviceDate": date().to_string(), "departWindow": { "after": "09:00:00" },
        }}),
    )
    .await;
    assert_eq!(status, 200, "{created}");
    (
        created["journeyId"].as_i64().unwrap(),
        created["legId"].as_i64().unwrap(),
    )
}

fn pick(uid: &str, times: Option<(&str, &str)>) -> Value {
    let mut body = json!({ "trainUid": uid, "serviceDate": date().to_string() });
    if let Some((departure, arrival)) = times {
        body["bookedDeparture"] = json!(at(departure));
        body["bookedArrival"] = json!(at(arrival));
    }
    body
}

/// The first leg's `calls` as `(boardStop, alightStop, departure, arrival)`.
async fn served(pool: &PgPool, cookie: &str, journey: i64) -> Option<(i64, i64, Value, Value)> {
    let detail = read_detail(&router(pool.clone()), cookie, journey).await;
    let calls = &detail["legs"][0]["calls"];
    (!calls.is_null()).then(|| {
        (
            calls["boardStop"].as_i64().unwrap(),
            calls["alightStop"].as_i64().unwrap(),
            calls["departure"].clone(),
            calls["arrival"].clone(),
        )
    })
}

/// Picking the second call stores and serves it; picking again without
/// times, or another train, never keeps the old ones.
#[tokio::test]
#[ignore = "requires DATABASE_URL (a migrated database); --test-threads=1"]
async fn the_call_picked_is_stored_served_and_never_outlives_its_train() {
    let pool = connect().await;
    let _schedules = seed(&pool).await;
    cleanup(&pool).await;
    let cookie = session(&pool).await;
    let (journey, leg) = window_journey(&pool, &cookie).await;
    let uri = format!("/Journeys/{journey}/legs/{leg}/train");
    let choose = async |body: &Value| {
        let (status, body) = post(&pool, &uri, &cookie, body).await;
        assert_eq!(status, 200, "{body}");
    };

    choose(&pick(LOOP, Some(("10:01", "10:30")))).await;
    assert_eq!(
        stored(&pool, leg).await,
        (Some(at("10:01")), Some(at("10:30")))
    );
    let second = served(&pool, &cookie, journey).await.expect("two calls");
    assert_eq!((second.0, second.1), (3, 4));
    assert_eq!(second.2, json!(at("10:01")));
    assert_eq!(second.3, json!(at("10:30")));
    assert_eq!(
        planned(&pool, leg).await,
        (Some(at("10:01")), Some(at("10:30")))
    );

    // The same train again, now for its first call: the plan follows.
    choose(&pick(LOOP, Some(("09:31", "10:30")))).await;
    assert_eq!(stored(&pool, leg).await.0, Some(at("09:31")));
    assert_eq!(planned(&pool, leg).await.0, Some(at("09:31")));

    // Another train, from a client that sends no times.
    choose(&pick(LATER, None)).await;
    assert_eq!(stored(&pool, leg).await, (None, None));
    assert_eq!(served(&pool, &cookie, journey).await.unwrap().0, 1);

    // Another train's times left by a service that does not know the
    // columns are not used.
    sqlx::query("UPDATE journey_legs SET booked_departure = $2, booked_arrival = $3 WHERE id = $1")
        .bind(leg)
        .bind(at("08:01"))
        .bind(at("08:30"))
        .execute(&pool)
        .await
        .expect("leave stale times");
    assert_eq!(served(&pool, &cookie, journey).await.unwrap().0, 1);
    cleanup(&pool).await;
}

/// Times the train does not call at are refused on every route that takes
/// them, and nothing is saved.
#[tokio::test]
#[ignore = "requires DATABASE_URL (a migrated database); --test-threads=1"]
async fn times_the_train_does_not_call_at_are_refused() {
    let pool = connect().await;
    let _schedules = seed(&pool).await;
    cleanup(&pool).await;
    let cookie = session(&pool).await;
    let (journey, leg) = window_journey(&pool, &cookie).await;
    let uri = format!("/Journeys/{journey}/legs/{leg}/train");
    for times in [("09:50", "10:30"), ("10:01", "10:00"), ("09:46", "10:30")] {
        let (status, body) = post(&pool, &uri, &cookie, &pick(LOOP, Some(times))).await;
        assert_eq!(status, 422, "{times:?} {body}");
        assert!(
            body.as_str().unwrap().contains("doesn't make those stops"),
            "{body}"
        );
    }
    let bound: Option<i64> =
        sqlx::query_scalar("SELECT train_subscription_id FROM journey_legs WHERE id = $1")
            .bind(leg)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(bound, None);

    let known = |departure: &str| {
        json!({
            "mode": "knownTrain", "trainUid": LOOP, "serviceDate": date().to_string(),
            "originCrs": "ZBB", "destinationCrs": "ZBD", "bookedDeparture": at(departure),
        })
    };
    let legs = format!("/Journeys/{journey}/legs");
    let (status, body) = post(&pool, &legs, &cookie, &known("09:50")).await;
    assert_eq!(status, 422, "{body}");
    let (status, body) = post(&pool, &legs, &cookie, &known("10:01")).await;
    assert_eq!(status, 200, "{body}");
    let added = body["legId"].as_i64().unwrap();
    assert_eq!(stored(&pool, added).await, (Some(at("10:01")), None));

    let itinerary = |departure: &str| {
        json!({ "legs": [{
            "trainUid": LOOP, "serviceDate": date().to_string(),
            "originCrs": "ZBB", "destinationCrs": "ZBD",
            "bookedDeparture": at(departure), "bookedArrival": at("10:30"),
        }]})
    };
    let (status, body) = post(&pool, "/Journeys/itinerary", &cookie, &itinerary("09:50")).await;
    assert_eq!(status, 422, "{body}");
    let (status, body) = post(&pool, "/Journeys/itinerary", &cookie, &itinerary("10:01")).await;
    assert_eq!(status, 200, "{body}");
    let saved = body["legId"].as_i64().unwrap();
    assert_eq!(
        stored(&pool, saved).await,
        (Some(at("10:01")), Some(at("10:30")))
    );
    cleanup(&pool).await;
}

/// Away at 01:50 BST, there at 01:10 GMT: the database takes both, and the
/// booked plan has the same two, though the train calls once at each station.
#[tokio::test]
#[ignore = "requires DATABASE_URL (a migrated database); --test-threads=1"]
async fn a_leg_over_the_repeated_hour_is_stored_in_order() {
    let pool = connect().await;
    let _schedules = seed(&pool).await;
    cleanup(&pool).await;
    let cookie = session(&pool).await;
    let (status, body) = post(
        &pool,
        "/Journeys",
        &cookie,
        &json!({ "leg": {
            "mode": "knownTrain", "trainUid": NIGHT, "serviceDate": night().to_string(),
            "originCrs": "ZBB", "destinationCrs": "ZBC",
            // The arrival as its first reading, an hour early.
            "bookedDeparture": "2026-10-25T00:50:00Z",
            "bookedArrival": "2026-10-25T00:10:00Z",
        }}),
    )
    .await;
    assert_eq!(status, 200, "{body}");
    let utc = |at: &str| at.parse::<DateTime<Utc>>().ok();
    let leg = body["legId"].as_i64().unwrap();
    let times = (utc("2026-10-25T00:50:00Z"), utc("2026-10-25T01:10:00Z"));
    assert_eq!(stored(&pool, leg).await, times);
    assert_eq!(planned(&pool, leg).await, times, "the booked plan");
    cleanup(&pool).await;
}

/// Retention takes the tracked train away and the calls picked with it.
#[tokio::test]
#[ignore = "requires DATABASE_URL (a migrated database); --test-threads=1"]
async fn a_leg_that_loses_its_train_loses_the_calls_picked() {
    let pool = connect().await;
    let _schedules = seed(&pool).await;
    cleanup(&pool).await;
    let cookie = session(&pool).await;
    let (journey, leg) = window_journey(&pool, &cookie).await;
    let uri = format!("/Journeys/{journey}/legs/{leg}/train");
    let (status, body) = post(&pool, &uri, &cookie, &pick(LOOP, Some(("10:01", "10:30")))).await;
    assert_eq!(status, 200, "{body}");
    // A leg kept after its subscription's own date has passed the cutoff.
    sqlx::query("UPDATE train_subscriptions SET service_date = '2001-01-01' WHERE user_id = $1")
        .bind(USER)
        .execute(&pool)
        .await
        .expect("age the subscription");
    crate::data::retention::prune_past_travel(
        &pool,
        "2001-02-01".parse().unwrap(),
        "2001-02-01T00:00:00Z".parse().unwrap(),
        &mut crate::data::retention::RetentionOutcome::default(),
    )
    .await
    .expect("prune");
    let train: Option<i64> =
        sqlx::query_scalar("SELECT train_subscription_id FROM journey_legs WHERE id = $1")
            .bind(leg)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(train, None);
    assert_eq!(stored(&pool, leg).await, (None, None));
    cleanup(&pool).await;
}

/// `POST /Journeys/itinerary` with a leg to a station the train calls at twice.
/// With the times the leg ends at the second call: the train getting to the
/// first is not its arrival. With no times it ends at the first.
#[tokio::test]
#[ignore = "requires DATABASE_URL (a migrated database); --test-threads=1"]
async fn an_itinerary_leg_is_judged_at_the_call_its_times_name() {
    let pool = connect().await;
    let _schedules = seed(&pool).await;
    cleanup(&pool).await;
    let cookie = session(&pool).await;
    let save = async |times: bool| {
        let mut leg = json!({
            "trainUid": LOOP, "serviceDate": date().to_string(),
            "originCrs": "ZBA", "destinationCrs": "ZBB",
        });
        if times {
            leg["bookedDeparture"] = json!(at("09:00"));
            leg["bookedArrival"] = json!(at("10:00"));
        }
        let body = json!({ "legs": [leg] });
        let (status, body) = post(&pool, "/Journeys/itinerary", &cookie, &body).await;
        assert_eq!(status, 200, "{body}");
        body["journeyId"].as_i64().unwrap()
    };
    let (picked, plain) = (save(true).await, save(false).await);
    let calls = async |journey| {
        let (board, alight, _, arrival) = served(&pool, &cookie, journey).await.expect("calls");
        (board, alight, arrival)
    };
    assert_eq!(calls(picked).await, (0, 3, json!(at("10:00"))));
    assert_eq!(calls(plain).await, (0, 1, json!(at("09:30"))));

    // Reported at each call in turn. The train is two days ahead, so that its
    // timetable is held; only the planned times say which call a report is for.
    let report = async |kind: &str, crs: &str, planned: &str, ago: i32| {
        sqlx::query(
            "INSERT INTO train_movement_events \
                 (trains_id, dedup_key, msg_type, event_type, loc_crs, planned_timestamp, \
                  gbtt_timestamp, actual_timestamp, variation_status, raw_body) \
             SELECT id, $7, '0003', $1, $2, $3, $3, \
                    now() - make_interval(mins => $4), 'ON TIME', '{}'::jsonb \
               FROM trains WHERE train_uid = $5 AND service_date = $6",
        )
        .bind(kind)
        .bind(crs)
        .bind(at(planned))
        .bind(ago)
        .bind(LOOP)
        .bind(date())
        .bind(format!("booked-call-{crs}-{planned}"))
        .execute(&pool)
        .await
        .expect("report");
    };
    let arrived = async |journey| {
        let detail = read_detail(&router(pool.clone()), &cookie, journey).await;
        detail["legs"][0]["arrivedAtDestination"].as_bool().unwrap()
    };
    report("DEPARTURE", "ZBA", "09:00", 90).await;
    report("ARRIVAL", "ZBB", "09:30", 60).await;
    assert_eq!((arrived(picked).await, arrived(plain).await), (false, true));
    report("ARRIVAL", "ZBB", "10:00", 30).await;
    assert_eq!((arrived(picked).await, arrived(plain).await), (true, true));
    cleanup(&pool).await;
}

async fn forget_key(pool: &PgPool, key: &str) {
    sqlx::query("DELETE FROM journey_idempotency_keys WHERE user_id = $1 AND idempotency_key = $2")
        .bind(USER)
        .bind(key)
        .execute(pool)
        .await
        .expect("forget the key");
}

/// An itinerary saved without the calls picked, then sent again under the same
/// `Idempotency-Key`: the same body, and `null` times, get the first answer;
/// the times added are another body, refused with nothing changed.
#[tokio::test]
#[ignore = "requires DATABASE_URL (a migrated database); --test-threads=1"]
async fn a_retry_that_adds_the_calls_picked_is_refused_as_a_key_reused() {
    const KEY: &str = "booked-call-retry";
    let pool = connect().await;
    let _schedules = seed(&pool).await;
    cleanup(&pool).await;
    forget_key(&pool, KEY).await;
    let cookie = session(&pool).await;
    let save = async |times: Option<(Value, Value)>| {
        let mut leg = json!({
            "trainUid": LOOP, "serviceDate": date().to_string(),
            "originCrs": "ZBA", "destinationCrs": "ZBB",
        });
        if let Some((departure, arrival)) = times {
            leg["bookedDeparture"] = departure;
            leg["bookedArrival"] = arrival;
        }
        let body = json!({ "legs": [leg] });
        post_keyed(&pool, "/Journeys/itinerary", &cookie, &body, Some(KEY)).await
    };
    let (status, first) = save(None).await;
    assert_eq!(status, 200, "{first}");
    assert_eq!(save(None).await, (200, first.clone()));
    assert_eq!(save(Some((Value::Null, Value::Null))).await, (200, first));

    let (status, refused) = save(Some((json!(at("09:00")), json!(at("10:00"))))).await;
    assert_eq!(status, 409, "{refused}");
    assert!(
        refused
            .to_string()
            .contains("already used for a different itinerary"),
        "{refused}"
    );
    let legs: Vec<Stored> = sqlx::query_as(
        "SELECT l.booked_departure, l.booked_arrival FROM journey_legs l \
           JOIN journeys j ON j.id = l.journey_id WHERE j.user_id = $1",
    )
    .bind(USER)
    .fetch_all(&pool)
    .await
    .expect("the user's legs");
    assert_eq!(legs, vec![(None, None)], "one journey, as first saved");
    forget_key(&pool, KEY).await;
    cleanup(&pool).await;
}

/// The same on a replace: the first answer again for the same body, and a
/// refusal that changes nothing for one with the times added.
#[tokio::test]
#[ignore = "requires DATABASE_URL (a migrated database); --test-threads=1"]
async fn a_replace_retried_with_the_calls_picked_is_refused_as_a_key_reused() {
    const KEY: &str = "booked-call-replace-retry";
    let pool = connect().await;
    let _schedules = seed(&pool).await;
    cleanup(&pool).await;
    forget_key(&pool, KEY).await;
    let cookie = session(&pool).await;
    let (journey, leg) = window_journey(&pool, &cookie).await;
    let uri = format!("/Journeys/{journey}/legs/{leg}/replace");
    let replace = async |times: Option<(&str, &str)>| {
        let mut taken = pick(LOOP, times);
        taken["originCrs"] = json!("ZBB");
        taken["destinationCrs"] = json!("ZBD");
        let body = json!({ "cause": "choice", "legs": [taken] });
        post_keyed(&pool, &uri, &cookie, &body, Some(KEY)).await
    };
    let (status, first) = replace(None).await;
    assert_eq!(status, 200, "{first}");
    assert_eq!(replace(None).await, (200, first));

    let (status, refused) = replace(Some(("10:01", "10:30"))).await;
    assert_eq!(status, 409, "{refused}");
    assert_eq!(
        refused,
        json!("This Idempotency-Key was already used for a different request.")
    );
    let legs: Vec<Stored> = sqlx::query_as(
        "SELECT booked_departure, booked_arrival FROM journey_legs WHERE journey_id = $1",
    )
    .bind(journey)
    .fetch_all(&pool)
    .await
    .expect("the journey's legs");
    assert_eq!(legs, vec![(None, None)], "one leg, as first replaced");
    forget_key(&pool, KEY).await;
    cleanup(&pool).await;
}
