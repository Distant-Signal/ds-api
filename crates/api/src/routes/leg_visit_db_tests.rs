//! A leg on a train that calls twice at its destination is judged at its own
//! call there (`data::leg_visit`), the same by `GET /Journeys/{id}`, its Delay
//! Repay and the recorded outcome, against a live database.

use chrono::NaiveDate;
use serde_json::{Value, json};
use sqlx::PgPool;

use super::leg_arrival_db_tests::{
    DATE, Leg, cleanup, connect, event, new_journey, read_detail, record_outcome, router,
    seed_train_leg, session, set_status,
};
use crate::data::leg_outcomes::record_final_arrivals;

const TIPLOCS: [(&str, &str); 4] = [
    ("LGVISA", "ZLA"),
    ("LGVISB", "ZLB"),
    ("LGVISC", "ZLC"),
    ("LGVISD", "ZLD"),
];

/// ZLA 09:00, ZLB 09:30, ZLC 09:45, ZLB 10:00, ZLD 10:30.
fn timetable() -> Value {
    let call = |tiploc: &str, kind: &str, arrival: Option<&str>, departure: Option<&str>| {
        json!({
            "tiploc": tiploc, "kind": kind, "dayOffset": 0,
            "bookedArrival": arrival, "bookedDeparture": departure,
            "publicArrival": arrival, "publicDeparture": departure,
            "workingArrival": arrival, "workingDeparture": departure,
        })
    };
    json!([
        call("LGVISA", "Origin", None, Some("09:00:00")),
        call("LGVISB", "Intermediate", Some("09:30:00"), Some("09:31:00")),
        call("LGVISC", "Intermediate", Some("09:45:00"), Some("09:46:00")),
        call("LGVISB", "Intermediate", Some("10:00:00"), Some("10:01:00")),
        call("LGVISD", "Terminate", Some("10:30:00"), None),
    ])
}

async fn clear(pool: &PgPool) {
    cleanup(pool).await;
    sqlx::query("DELETE FROM tiploc_crs WHERE tiploc LIKE 'LGVIS%'")
        .execute(pool)
        .await
        .expect("delete crosswalk");
    sqlx::query("DELETE FROM schedule_calling_points_full WHERE uid LIKE 'LEGARR%'")
        .execute(pool)
        .await
        .expect("delete timetable");
}

/// A leg ZLA to ZLB on that train, run on [`DATE`]; `(trains_id, leg_id)`.
async fn seed(
    pool: &PgPool,
    journey: i64,
    order: i32,
    uid: &'static str,
    status: &'static str,
) -> (i64, i64) {
    for (tiploc, crs) in TIPLOCS {
        sqlx::query(
            "INSERT INTO tiploc_crs (tiploc, crs, station_name, stanox, source_sequence) \
             VALUES ($1, $2, $1, $1, 1) ON CONFLICT DO NOTHING",
        )
        .bind(tiploc)
        .bind(crs)
        .execute(pool)
        .await
        .expect("seed crosswalk");
    }
    let ids = seed_train_leg(
        pool,
        journey,
        order,
        &Leg {
            uid,
            train_ends: ("ZLA", "ZLD"),
            status,
            running_delay: 6,
            ends: ("ZLA", "ZLB"),
            date: date(),
        },
    )
    .await;
    sqlx::query("UPDATE trains SET calling_points = $2 WHERE id = $1")
        .bind(ids.0)
        .bind(timetable())
        .execute(pool)
        .await
        .expect("store the timetable");
    ids
}

fn date() -> NaiveDate {
    DATE.parse().unwrap()
}

async fn recorded(pool: &PgPool, leg_id: i64) -> (Option<i32>, Option<bool>) {
    sqlx::query_as(
        "SELECT final_arrival_delay_minutes, final_train_cancelled \
         FROM journey_legs WHERE id = $1 AND final_recorded_at IS NOT NULL",
    )
    .bind(leg_id)
    .fetch_one(pool)
    .await
    .expect("a recorded leg")
}

/// Got off at the first call: the train coming back later changes nothing,
/// on the page, in Delay Repay or in the record.
#[tokio::test]
#[ignore = "requires DATABASE_URL (a migrated database); --test-threads=1"]
async fn the_trains_return_does_not_move_a_legs_arrival() {
    let pool = connect().await;
    clear(&pool).await;
    let cookie = session(&pool).await;
    let journey = new_journey(&pool).await;
    let (train, leg_id) = seed(&pool, journey, 1, "LEGARR80", "en_route").await;
    let router = router(pool.clone());
    event(
        &pool,
        train,
        ("v-dep", "DEPARTURE", "ZLA"),
        ("09:00", "09:00"),
    )
    .await;
    event(
        &pool,
        train,
        ("v-arr1", "ARRIVAL", "ZLB"),
        ("09:30", "09:32"),
    )
    .await;

    let check = async |step: &str| {
        let detail = read_detail(&router, &cookie, journey).await;
        let leg = &detail["legs"][0];
        assert_eq!(leg["arrivedAtDestination"], true, "{step}: {leg}");
        assert_eq!(leg["arrivedAt"], format!("{DATE}T09:32:00Z"), "{step}");
        assert_eq!(leg["trackedTrainState"]["delayMinutes"], 2, "{step}");
        assert_eq!(leg["delayRepay"]["delayMinutes"], 2, "{step}");
        assert_eq!(leg["delayRepay"]["outcome"], "arrived", "{step}");
    };
    check("first call").await;
    event(
        &pool,
        train,
        ("v-arr2", "ARRIVAL", "ZLB"),
        ("10:00", "10:40"),
    )
    .await;
    check("the train is back, 40 late").await;

    record_final_arrivals(&pool, date() + chrono::Days::new(1))
        .await
        .expect("sweep");
    assert_eq!(recorded(&pool, leg_id).await, (Some(2), Some(false)));
    check("recorded").await;
    clear(&pool).await;
}

/// The train ran through the first call: not an arrival at the second, not
/// reached for Delay Repay, and recorded as cancelled. An arrival recorded
/// before this rule is neither rewritten nor hidden.
#[tokio::test]
#[ignore = "requires DATABASE_URL (a migrated database); --test-threads=1"]
async fn a_missed_call_is_not_reached_even_when_the_train_comes_back() {
    let pool = connect().await;
    clear(&pool).await;
    let cookie = session(&pool).await;
    let journey = new_journey(&pool).await;
    let (train, leg_id) = seed(&pool, journey, 1, "LEGARR81", "completed").await;
    let (older, older_leg) = seed(&pool, journey, 2, "LEGARR82", "completed").await;
    let router = router(pool.clone());
    for train in [train, older] {
        event(
            &pool,
            train,
            ("m-dep", "DEPARTURE", "ZLA"),
            ("09:00", "09:00"),
        )
        .await;
        event(&pool, train, ("m-pass", "PASS", "ZLB"), ("09:30", "09:31")).await;
        event(
            &pool,
            train,
            ("m-arr", "ARRIVAL", "ZLB"),
            ("10:00", "10:20"),
        )
        .await;
    }
    record_outcome(&pool, older_leg, Some(20), false).await;
    record_final_arrivals(&pool, date() + chrono::Days::new(1))
        .await
        .expect("sweep");
    assert_eq!(recorded(&pool, leg_id).await, (None, Some(true)));
    assert_eq!(
        recorded(&pool, older_leg).await,
        (Some(20), Some(false)),
        "never rewritten"
    );

    let detail = read_detail(&router, &cookie, journey).await;
    let (missed, saved) = (&detail["legs"][0], &detail["legs"][1]);
    assert_eq!(missed["arrivedAtDestination"], false, "{missed}");
    assert_eq!(missed["arrivedAt"], Value::Null);
    assert_eq!(missed["delayRepay"]["outcome"], "notReached", "{missed}");
    assert_eq!(missed["delayRepay"]["delayMinutes"], Value::Null);
    assert_eq!(saved["arrivedAtDestination"], true, "{saved}");
    assert_eq!(saved["trackedTrainState"]["delayMinutes"], 20, "{saved}");
    assert_eq!(saved["delayRepay"]["outcome"], "arrived", "{saved}");
    assert_eq!(saved["delayRepay"]["delayMinutes"], 20);
    clear(&pool).await;
}

/// Cancelled after the first call: the leg still arrived. Cancelled with
/// nothing reported there: it did not.
#[tokio::test]
#[ignore = "requires DATABASE_URL (a migrated database); --test-threads=1"]
async fn a_cancellation_after_the_first_call_does_not_undo_the_arrival() {
    let pool = connect().await;
    clear(&pool).await;
    let cookie = session(&pool).await;
    let journey = new_journey(&pool).await;
    let (made, _) = seed(&pool, journey, 1, "LEGARR83", "en_route").await;
    let (never, _) = seed(&pool, journey, 2, "LEGARR84", "en_route").await;
    let router = router(pool.clone());
    event(&pool, made, ("c-arr", "ARRIVAL", "ZLB"), ("09:30", "09:34")).await;
    for train in [made, never] {
        set_status(&pool, train, "cancelled").await;
    }
    let detail = read_detail(&router, &cookie, journey).await;
    let (first, second) = (&detail["legs"][0], &detail["legs"][1]);
    assert_eq!(first["arrivedAt"], format!("{DATE}T09:34:00Z"), "{first}");
    assert_eq!(first["delayRepay"]["outcome"], "arrived");
    assert_eq!(first["delayRepay"]["delayMinutes"], 4);
    assert_eq!(second["arrivedAtDestination"], false, "{second}");
    assert_eq!(second["delayRepay"]["outcome"], "notReached");
    clear(&pool).await;
}

/// No report at the first call: no arrival is claimed from the second. With
/// no timetable to tell the calls apart, the latest arrival stands, as
/// before.
#[tokio::test]
#[ignore = "requires DATABASE_URL (a migrated database); --test-threads=1"]
async fn an_unreported_call_waits_and_a_train_with_no_timetable_keeps_the_old_rule() {
    let pool = connect().await;
    clear(&pool).await;
    let cookie = session(&pool).await;
    let journey = new_journey(&pool).await;
    let (train, _) = seed(&pool, journey, 1, "LEGARR85", "en_route").await;
    let router = router(pool.clone());
    event(
        &pool,
        train,
        ("u-arr", "ARRIVAL", "ZLB"),
        ("10:00", "10:03"),
    )
    .await;
    let detail = read_detail(&router, &cookie, journey).await;
    let leg = &detail["legs"][0];
    assert_eq!(leg["arrivedAtDestination"], false, "{leg}");
    assert_eq!(leg["trackedTrainState"]["delayProvisional"], true);
    assert_eq!(leg["delayRepay"]["outcome"], Value::Null);

    sqlx::query("UPDATE trains SET calling_points = NULL WHERE id = $1")
        .bind(train)
        .execute(&pool)
        .await
        .expect("drop the timetable");
    let detail = read_detail(&router, &cookie, journey).await;
    let leg = &detail["legs"][0];
    assert_eq!(leg["arrivedAt"], format!("{DATE}T10:03:00Z"), "{leg}");
    assert_eq!(leg["delayRepay"]["delayMinutes"], 3);
    clear(&pool).await;
}

/// Darwin's skipped stations name ZLB, which the train calls at twice: they
/// may mean the second call, so nothing is recorded as missed.
#[tokio::test]
#[ignore = "requires DATABASE_URL (a migrated database); --test-threads=1"]
async fn a_skipped_station_is_not_guessed_to_be_the_legs_call() {
    let pool = connect().await;
    clear(&pool).await;
    let cookie = session(&pool).await;
    let journey = new_journey(&pool).await;
    let router = router(pool.clone());
    let (train, leg_id) = seed(&pool, journey, 1, "LEGARR87", "completed").await;
    sqlx::query("UPDATE trains SET skipped_stations = '{ZLB}' WHERE id = $1")
        .bind(train)
        .execute(&pool)
        .await
        .expect("skip");
    event(
        &pool,
        train,
        ("s-dep", "DEPARTURE", "ZLA"),
        ("09:00", "09:00"),
    )
    .await;
    event(
        &pool,
        train,
        ("s-end", "ARRIVAL", "ZLD"),
        ("10:30", "10:30"),
    )
    .await;
    let detail = read_detail(&router, &cookie, journey).await;
    assert_ne!(
        detail["legs"][0]["delayRepay"]["outcome"], "notReached",
        "{detail}"
    );
    record_final_arrivals(&pool, date() + chrono::Days::new(1))
        .await
        .expect("sweep");
    // Nor as an arrival: nothing is known, and the page says so.
    assert_eq!(recorded(&pool, leg_id).await, (None, None));
    let detail = read_detail(&router, &cookie, journey).await;
    let leg = &detail["legs"][0];
    assert_eq!(leg["arrivedAtDestination"], false, "{leg}");
    assert_eq!(leg["arrivedAt"], Value::Null);
    clear(&pool).await;
}

/// Publishes [`timetable`]'s calls for `uid`, `later` after their stored
/// times.
async fn publish(pool: &PgPool, uid: &str, later: &str) {
    sqlx::query(
        "INSERT INTO schedule_calling_points_full \
             (service_date, uid, seq, tiploc, kind, booked_arrival, booked_departure, \
              day_offset, public_arrival, public_departure, working_arrival, \
              working_departure) \
         SELECT $1, $2, p.n - 1, p.call->>'tiploc', LOWER(p.call->>'kind'), t.arr, t.dep, 0, \
                t.arr, t.dep, t.arr, t.dep \
         FROM jsonb_array_elements($3::jsonb) WITH ORDINALITY AS p(call, n) \
         CROSS JOIN LATERAL (SELECT \
             (p.call->>'bookedArrival')::time + $4::interval AS arr, \
             (p.call->>'bookedDeparture')::time + $4::interval AS dep) t",
    )
    .bind(date())
    .bind(uid)
    .bind(timetable())
    .bind(later)
    .execute(pool)
    .await
    .expect("publish the timetable");
}

/// The stored calls are 20 minutes out of date (09:30 and 10:00, now 09:50
/// and 10:20): the published ones say which call each report is for.
#[tokio::test]
#[ignore = "requires DATABASE_URL (a migrated database); --test-threads=1"]
async fn a_retimed_train_is_judged_at_its_published_times() {
    let pool = connect().await;
    clear(&pool).await;
    let cookie = session(&pool).await;
    let journey = new_journey(&pool).await;
    let router = router(pool.clone());
    let (train, _) = seed(&pool, journey, 1, "LEGARR88", "en_route").await;
    publish(&pool, "LEGARR88", "20 minutes").await;
    event(
        &pool,
        train,
        ("r-arr", "ARRIVAL", "ZLB"),
        ("09:50", "09:53"),
    )
    .await;
    let detail = read_detail(&router, &cookie, journey).await;
    let leg = &detail["legs"][0];
    assert_eq!(leg["arrivedAt"], format!("{DATE}T09:53:00Z"), "{leg}");
    assert_eq!(leg["delayRepay"]["delayMinutes"], 3);
    clear(&pool).await;
}

/// Picked at the second call, 10:01, on a train since retimed to 09:51 and
/// 10:21: still the second call. The same train picked by a window that only
/// the retimed second call is in: the change onto it is timed at that call,
/// though the page's own stops are the stored ones.
#[tokio::test]
#[ignore = "requires DATABASE_URL (a migrated database); --test-threads=1"]
async fn a_retimed_train_keeps_the_call_picked_and_its_connection() {
    let pool = connect().await;
    clear(&pool).await;
    let cookie = session(&pool).await;
    let router = router(pool.clone());
    let journey = new_journey(&pool).await;
    // Off at ZLB at 09:30, then the retimed train from there.
    seed(&pool, journey, 1, "LEGARR89", "en_route").await;
    let (train, leg_id) = seed(&pool, journey, 2, "LEGARR90", "en_route").await;
    publish(&pool, "LEGARR90", "20 minutes").await;
    sqlx::query(
        "UPDATE journey_legs SET origin_crs = 'ZLB', destination_crs = 'ZLD' WHERE id = $1",
    )
    .bind(leg_id)
    .execute(&pool)
    .await
    .expect("move the leg");
    for (key, booked, actual) in [("p-dep1", "09:51", "09:52"), ("p-dep2", "10:21", "10:25")] {
        event(&pool, train, (key, "DEPARTURE", "ZLB"), (booked, actual)).await;
    }
    let check = async |step: &str| {
        let detail = read_detail(&router, &cookie, journey).await;
        let leg = &detail["legs"][1];
        assert_eq!(
            leg["delayRepay"]["boardingActualDeparture"],
            format!("{DATE}T10:25:00Z"),
            "{step}: {leg}"
        );
        // Stored times: 09:30 to 10:01.
        assert_eq!(leg["connection"]["gapMinutes"], 31, "{step}: {leg}");
    };
    sqlx::query(
        "UPDATE train_subscriptions SET pin_origin_crs = 'ZLB', pin_scheduled_departure = $2 \
         WHERE trains_id = $1",
    )
    .bind(train)
    .bind(
        format!("{DATE}T10:01:00Z")
            .parse::<chrono::DateTime<chrono::Utc>>()
            .unwrap(),
    )
    .execute(&pool)
    .await
    .expect("pin the second call");
    check("pinned").await;

    sqlx::query(
        "UPDATE train_subscriptions SET pin_scheduled_departure = NULL WHERE trains_id = $1",
    )
    .bind(train)
    .execute(&pool)
    .await
    .expect("forget the pin");
    sqlx::query("UPDATE journey_legs SET depart_after = '10:10' WHERE id = $1")
        .bind(leg_id)
        .execute(&pool)
        .await
        .expect("set the window");
    check("window").await;
    clear(&pool).await;
}

/// The filter before anything else is read names a train that calls twice at
/// the station by the published or the stored timetable, and no other.
#[tokio::test]
#[ignore = "requires DATABASE_URL (a migrated database); --test-threads=1"]
async fn only_trains_that_may_call_twice_at_the_station_are_read() {
    let pool = connect().await;
    clear(&pool).await;
    session(&pool).await;
    let journey = new_journey(&pool).await;
    let (stored, _) = seed(&pool, journey, 1, "LEGARR91", "en_route").await;
    let (published, _) = seed(&pool, journey, 2, "LEGARR92", "en_route").await;
    publish(&pool, "LEGARR92", "0 minutes").await;
    let (passes, _) = seed(&pool, journey, 3, "LEGARR93", "en_route").await;
    publish(&pool, "LEGARR93", "0 minutes").await;
    let (neither, _) = seed(&pool, journey, 4, "LEGARR94", "en_route").await;
    sqlx::query("UPDATE trains SET calling_points = NULL WHERE id = ANY($1)")
        .bind([published, passes, neither])
        .execute(&pool)
        .await
        .expect("drop the stored timetables");
    // Runs through ZLB the second time.
    sqlx::query(
        "UPDATE schedule_calling_points_full SET kind = 'intermediate', booked_arrival = NULL, \
             booked_departure = NULL, public_arrival = NULL, public_departure = NULL, \
             working_arrival = NULL, working_departure = NULL, working_pass = '10:00' \
         WHERE uid = 'LEGARR93' AND seq = 3",
    )
    .execute(&ds_store::test_support::schedule_fixture_pool(&pool).await)
    .await
    .expect("make it a pass");
    let named = async |crs: &str| {
        let ends: Vec<(i64, String)> = [stored, published, passes, neither]
            .map(|id| (id, crs.to_string()))
            .to_vec();
        let mut ids = crate::data::journey::trains_calling_twice(&pool, &ends)
            .await
            .expect("find the trains");
        ids.sort_unstable();
        ids
    };
    assert_eq!(named("ZLB").await, [stored, published]);
    assert_eq!(named("ZLC").await, Vec::<i64>::new());
    clear(&pool).await;
}

/// A leg boarding at the second call (its window says so) has Delay Repay's
/// boarding facts from there.
#[tokio::test]
#[ignore = "requires DATABASE_URL (a migrated database); --test-threads=1"]
async fn a_window_leg_boards_at_the_call_inside_its_window() {
    let pool = connect().await;
    clear(&pool).await;
    let cookie = session(&pool).await;
    let journey = new_journey(&pool).await;
    let (train, leg_id) = seed(&pool, journey, 1, "LEGARR86", "en_route").await;
    sqlx::query(
        "UPDATE journey_legs SET origin_crs = 'ZLB', destination_crs = 'ZLD', \
             depart_after = '09:50' WHERE id = $1",
    )
    .bind(leg_id)
    .execute(&pool)
    .await
    .expect("move the leg");
    let router = router(pool.clone());
    // The first call's departure is received last: only the call says which.
    event(
        &pool,
        train,
        ("w-dep2", "DEPARTURE", "ZLB"),
        ("10:01", "10:08"),
    )
    .await;
    event(
        &pool,
        train,
        ("w-dep1", "DEPARTURE", "ZLB"),
        ("09:31", "09:31"),
    )
    .await;
    let detail = read_detail(&router, &cookie, journey).await;
    let repay = &detail["legs"][0]["delayRepay"];
    assert_eq!(
        repay["boardingActualDeparture"],
        format!("{DATE}T10:08:00Z"),
        "{repay}"
    );
    assert_eq!(repay["boardingDelayMinutes"], 7);
    clear(&pool).await;
}
